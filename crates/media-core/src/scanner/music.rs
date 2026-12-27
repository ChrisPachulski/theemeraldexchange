//! Music library scanning, tag classification, album artwork resolution, and track pruning.

use super::*;

// ── Music library ─────────────────────────────────────────────────────────
//
// Audio reuses every existing mechanism: the same `media_files` rows (probed by
// the same ffprobe path, served by the same range-capable `stream_file`), plus
// three thin catalog tables (artists/albums/tracks). Classification is pure
// tag-reading — no TMDB, no filename regex — so a music scan is far simpler than
// the video pass and stays wholly independent of its prune/GC logic.

/// Audio extensions the music scanner considers. Shared so tests and the walker
/// agree.
pub const AUDIO_EXTENSIONS: &[&str] = &["mp3", "m4a", "aac", "flac", "ogg", "opus", "wav"];

pub fn is_audio_file(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, ext)| AUDIO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct MusicScanReport {
    pub files_seen: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub tracks: usize,
    /// `media_files` rows removed because their audio file vanished from disk
    /// (the delete cascades the backing tracks; empty albums/artists are swept).
    pub files_removed: usize,
    pub errors: usize,
}

/// Classified music metadata for one file: artist (album_artist ?? artist ??
/// "Unknown Artist"), album ?? "Unknown Album", title ?? filename stem, plus an
/// optional track number and release year parsed from the tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicMeta {
    pub artist: String,
    pub album: String,
    pub title: String,
    pub track_no: Option<i64>,
    pub year: Option<i64>,
}

/// The leading integer of a tag like `"1/12"` or `" 03 "` → `1` / `3`.
pub(crate) fn parse_leading_int(s: &str) -> Option<i64> {
    let digits: String = s.trim().chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// A 4-digit 1900–2099 year prefixing a `date`/`year` tag (`"1959-08-17"` →
/// `1959`). Anything shorter or out of range yields `None`.
pub(crate) fn parse_leading_year(s: &str) -> Option<i64> {
    let digits: String = s.trim().chars().take_while(char::is_ascii_digit).collect();
    if digits.len() >= 4
        && let Ok(y) = digits[..4].parse::<i64>()
        && (1900..=2099).contains(&y)
    {
        return Some(y);
    }
    None
}

/// Classify a track from its container-level tags plus the filename stem.
/// Pure and exhaustively unit-testable (mirrors [`filename::parse_filename`]).
pub fn classify_music(tags: &std::collections::BTreeMap<String, String>, stem: &str) -> MusicMeta {
    let get = |k: &str| tags.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    let artist = get("album_artist")
        .or_else(|| get("albumartist"))
        .or_else(|| get("artist"))
        .unwrap_or("Unknown Artist")
        .to_string();
    let album = get("album").unwrap_or("Unknown Album").to_string();
    let title = match get("title") {
        Some(t) => t.to_string(),
        None => {
            let s = stem.trim();
            if s.is_empty() {
                "Unknown Track".to_string()
            } else {
                s.to_string()
            }
        }
    };
    let track_no = get("track")
        .or_else(|| get("tracknumber"))
        .and_then(parse_leading_int);
    let year = get("date")
        .or_else(|| get("year"))
        .or_else(|| get("originaldate"))
        .and_then(parse_leading_year);
    MusicMeta {
        artist,
        album,
        title,
        track_no,
        year,
    }
}

/// One audio file collected by the blocking walk phase.
pub(super) struct WalkedAudio {
    pub(super) path: std::path::PathBuf,
    pub(super) path_str: String,
    pub(super) stem: String,
    pub(super) size_bytes: i64,
    pub(super) mtime: String,
}

/// Enumerating outcome for the music roots: candidate files, error tally, and
/// the roots healthy enough to prune against (same guard as the video walk — a
/// missing/errored root must never look like "every track was deleted").
pub(super) struct AudioWalkOutcome {
    pub(super) files: Vec<WalkedAudio>,
    pub(super) errors: usize,
    pub(super) prunable_roots: Vec<std::path::PathBuf>,
}

/// Walk every audio file under `roots`. Pure blocking FS work — run inside
/// `spawn_blocking`, never directly on the async runtime.
fn walk_audio_roots(roots: &[std::path::PathBuf]) -> AudioWalkOutcome {
    walk_matching_roots(roots, is_audio_file, "music")
}

/// Walk every file matching `matches` under `roots` (shared by the music,
/// audiobook, and photo scans). Pure blocking FS work — run inside
/// `spawn_blocking`, never directly on the async runtime.
pub(super) fn walk_matching_roots(
    roots: &[std::path::PathBuf],
    matches: fn(&str) -> bool,
    label: &str,
) -> AudioWalkOutcome {
    let mut out = AudioWalkOutcome {
        files: Vec::new(),
        errors: 0,
        prunable_roots: Vec::new(),
    };
    for root in roots {
        if !root.is_dir() {
            tracing::error!(
                root = %root.display(),
                "{label} root missing or not a directory; skipping walk AND excluding \
                 it from the missing-file prune (its rows are kept)"
            );
            out.errors += 1;
            continue;
        }
        let mut root_errors = 0usize;
        let first = out.files.len();
        for entry in WalkDir::new(root).follow_links(true) {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("{label} walk error under {}: {e}", root.display());
                    root_errors += 1;
                    continue;
                }
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str() else {
                continue;
            };
            if !matches(name) {
                continue;
            }
            let path = entry.path();
            let Some(path_str) = path.to_str().map(str::to_string) else {
                continue;
            };
            let (size_bytes, mtime) = match file_stat(path) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("stat failed for {path_str}: {e}");
                    root_errors += 1;
                    continue;
                }
            };
            let stem = name
                .rsplit_once('.')
                .map(|(s, _)| s)
                .unwrap_or(name)
                .to_string();
            out.files.push(WalkedAudio {
                path: path.to_path_buf(),
                path_str,
                stem,
                size_bytes,
                mtime,
            });
        }
        if root_errors == 0 && prune::populated(root, out.files.len() - first) {
            out.prunable_roots.push(root.clone());
        }
        out.errors += root_errors;
    }
    prune::protect_submounts(&mut out.prunable_roots, roots.iter().map(PathBuf::as_path));
    out
}

/// Run one music scan pass over `roots`. Probes new/changed audio files (skips
/// files whose `(path, size, mtime)` are unchanged, exactly like the video
/// pass), upserts artists/albums/tracks, then prunes vanished tracks under
/// healthy roots. Empty `roots` is a no-op (the M3-only posture).
pub async fn scan_music_once(
    db: &Db,
    roots: &[std::path::PathBuf],
    art_dir: &std::path::Path,
    images: &crate::artwork::Store,
) -> Result<MusicScanReport, AppError> {
    scan_music_once_with_probe_bin(db, roots, art_dir, images, "ffprobe").await
}

pub(super) async fn scan_music_once_with_probe_bin(
    db: &Db,
    roots: &[std::path::PathBuf],
    art_dir: &std::path::Path,
    images: &crate::artwork::Store,
    ffprobe_bin: &str,
) -> Result<MusicScanReport, AppError> {
    let mut report = MusicScanReport::default();
    if roots.is_empty() {
        return Ok(report);
    }

    let roots_owned = roots.to_vec();
    let walk = tokio::task::spawn_blocking(move || walk_audio_roots(&roots_owned))
        .await
        .map_err(|e| AppError::Internal(format!("music walk task failed: {e}")))?;
    report.files_seen = walk.files.len();
    report.errors = walk.errors;

    for file in &walk.files {
        let path_str = &file.path_str;
        match existing_stat(db, path_str).await {
            // Unchanged since last scan → already indexed; skip the reprobe.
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
                match index_music_file(
                    db,
                    path_str,
                    file.size_bytes,
                    &file.mtime,
                    &probed,
                    &file.stem,
                    Some((art_dir, images)),
                )
                .await
                {
                    Ok(()) => {
                        if is_update {
                            report.files_updated += 1;
                        } else {
                            report.files_added += 1;
                        }
                        report.tracks += 1;
                    }
                    Err(e) => {
                        tracing::warn!("music index failed for {path_str}: {e}");
                        report.errors += 1;
                    }
                }
            }
            Err(e) => {
                tracing::warn!("music lookup failed for {path_str}: {e}");
                report.errors += 1;
            }
        }
    }

    match prune_missing_music(db, &walk.prunable_roots, art_dir, images).await {
        Ok(removed) => report.files_removed = removed,
        Err(e) => {
            tracing::warn!("music prune failed: {e}");
            report.errors += 1;
        }
    }

    Ok(report)
}

/// [`scan_music_once`] on its own spawned task so a panic surfaces as `Err`
/// rather than unwinding the caller (mirrors [`scan_once_isolated`]).
pub async fn scan_music_isolated(
    db: Db,
    roots: Vec<std::path::PathBuf>,
    art_dir: std::path::PathBuf,
    images: std::sync::Arc<crate::artwork::Store>,
) -> Result<MusicScanReport, AppError> {
    match tokio::spawn(async move { scan_music_once(&db, &roots, &art_dir, &images).await }).await {
        Ok(result) => result,
        Err(e) => Err(AppError::Internal(format!("music scan task panicked: {e}"))),
    }
}

/// Upsert one audio file into `media_files` + artists/albums/tracks. The track
/// is keyed on its backing `media_file_id`, so a rescan of the same file never
/// duplicates it; the artist/album upserts dedup on name / (artist, title).
/// With `art` (the artwork dir and image store), albums without art get it
/// resolved (folder image first, the tag picture second, see
/// [`resolve_art`]); `None` skips art (tests).
#[allow(clippy::too_many_arguments)]
pub(super) async fn index_music_file(
    db: &Db,
    path: &str,
    size_bytes: i64,
    mtime: &str,
    probe: &FileProbe,
    stem: &str,
    art: Option<(&std::path::Path, &crate::artwork::Store)>,
) -> Result<(), AppError> {
    let (file_id, _scanned_at) = upsert_media_file(db, path, size_bytes, mtime, probe).await?;
    let meta = classify_music(&probe.format_tags, stem);
    let artist_id = upsert_artist(db, &meta.artist).await?;
    let album_id = upsert_album(db, artist_id, &meta.album, meta.year).await?;
    upsert_track(
        db,
        album_id,
        file_id,
        &meta.title,
        meta.track_no,
        probe.duration_secs,
    )
    .await?;
    if let Some((art_dir, images)) = art {
        resolve_art(db, "album", album_id, path, art_dir, images).await?;
    }
    Ok(())
}

/// Fill `{kind}s.art_path` for row `id` if it is still NULL (`kind` is
/// `album` or `audiobook`): a folder image beside `media_path` wins
/// (referenced in place, no copy); otherwise the tag picture is written once
/// to `art_dir/{kind}_{id}.{jpg|png}`. Best-effort: a file with no readable
/// picture just leaves the row artless. Setting art drops any stale `images`
/// row and variants for the id.
pub(super) async fn resolve_art(
    db: &Db,
    kind: &'static str,
    id: i64,
    media_path: &str,
    art_dir: &Path,
    images: &crate::artwork::Store,
) -> Result<(), AppError> {
    let (select, update) = match kind {
        "album" => (
            "SELECT art_path FROM albums WHERE id = ?",
            "UPDATE albums SET art_path = ? WHERE id = ? AND art_path IS NULL",
        ),
        _ => (
            "SELECT art_path FROM audiobooks WHERE id = ?",
            "UPDATE audiobooks SET art_path = ? WHERE id = ? AND art_path IS NULL",
        ),
    };
    let current: Option<Option<String>> = sqlx::query_scalar(select)
        .bind(id)
        .fetch_optional(&db.pool)
        .await?;
    if !matches!(current, Some(None)) {
        return Ok(()); // already has art (or the row vanished)
    }

    let media = std::path::PathBuf::from(media_path);
    let art_dir = art_dir.to_path_buf();
    let art = tokio::task::spawn_blocking(move || {
        media.parent().and_then(find_folder_art).or_else(|| {
            let (bytes, ext) = read_embedded_art(&media)?;
            let dest = art_dir.join(format!("{kind}_{id}.{ext}"));
            std::fs::create_dir_all(&art_dir).ok()?;
            std::fs::write(&dest, bytes).ok()?;
            Some(dest)
        })
    })
    .await
    .unwrap_or(None);

    if let Some(art) = art.as_deref().and_then(Path::to_str) {
        let set = sqlx::query(update)
            .bind(art)
            .bind(id)
            .execute(&db.pool)
            .await?;
        if set.rows_affected() > 0 {
            crate::artwork::invalidate(db, images, &format!("{kind}/{id}")).await?;
        }
    }
    Ok(())
}

/// A conventional album image in `dir`: {cover,folder,front,album} ×
/// {jpg,jpeg,png,webp}, case-insensitive. Blocking FS — call off-runtime.
pub fn find_folder_art(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    const STEMS: &[&str] = &["cover", "folder", "front", "album"];
    const EXTS: &[&str] = &["jpg", "jpeg", "png", "webp"];
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        if let Some((stem, ext)) = name.rsplit_once('.')
            && STEMS.contains(&stem)
            && EXTS.contains(&ext)
            && entry.file_type().map(|t| t.is_file()).unwrap_or(false)
        {
            return Some(entry.path());
        }
    }
    None
}

/// The cover picture in `path`'s tags (CoverFront first, else the first
/// picture of any tag) as raw bytes plus the extension its MIME type maps to:
/// `png` for PNG, `jpg` otherwise (the image route sniffs content, not the
/// extension). `None` when lofty cannot read the file or it has no picture.
/// Blocking file I/O; audio properties are not parsed.
pub fn read_embedded_art(path: &Path) -> Option<(Vec<u8>, &'static str)> {
    use lofty::config::ParseOptions;
    use lofty::file::TaggedFileExt;
    use lofty::picture::{MimeType, PictureType};
    let tagged = lofty::probe::Probe::open(path)
        .ok()?
        .options(ParseOptions::new().read_properties(false))
        .guess_file_type()
        .ok()?
        .read()
        .ok()?;
    let pictures = || tagged.tags().iter().flat_map(|t| t.pictures());
    let pic = pictures()
        .find(|p| p.pic_type() == PictureType::CoverFront)
        .or_else(|| pictures().next())?;
    let ext = if pic.mime_type() == Some(&MimeType::Png) {
        "png"
    } else {
        "jpg"
    };
    Some((pic.data().to_vec(), ext))
}

/// Remove what a pruned album/audiobook leaves behind: its extracted cover
/// in `art_dir` (never folder art, which belongs to the library), its
/// `images` row and its resized variants under `cache/{kind}/{id}`. The
/// unlinks run inline (a few files).
pub(super) async fn remove_art(
    db: &Db,
    art_dir: &Path,
    images: &crate::artwork::Store,
    kind: &str,
    id: i64,
) -> Result<(), AppError> {
    for ext in ["jpg", "png"] {
        let _ = std::fs::remove_file(art_dir.join(format!("{kind}_{id}.{ext}")));
    }
    crate::artwork::invalidate(db, images, &format!("{kind}/{id}")).await?;
    Ok(())
}

/// Get-or-create an artist by its UNIQUE name, returning its id.
async fn upsert_artist(db: &Db, name: &str) -> Result<i64, AppError> {
    sqlx::query("INSERT INTO artists (name) VALUES (?) ON CONFLICT(name) DO NOTHING")
        .bind(name)
        .execute(&db.pool)
        .await?;
    let id = sqlx::query_scalar("SELECT id FROM artists WHERE name = ?")
        .bind(name)
        .fetch_one(&db.pool)
        .await?;
    Ok(id)
}

/// Get-or-create an album by UNIQUE `(artist_id, title)`, backfilling `year`
/// when a later scan supplies one. Returns its id.
async fn upsert_album(
    db: &Db,
    artist_id: i64,
    title: &str,
    year: Option<i64>,
) -> Result<i64, AppError> {
    sqlx::query(
        "INSERT INTO albums (artist_id, title, year) VALUES (?, ?, ?) \
         ON CONFLICT(artist_id, title) DO UPDATE SET year = COALESCE(excluded.year, year)",
    )
    .bind(artist_id)
    .bind(title)
    .bind(year)
    .execute(&db.pool)
    .await?;
    let id = sqlx::query_scalar("SELECT id FROM albums WHERE artist_id = ? AND title = ?")
        .bind(artist_id)
        .bind(title)
        .fetch_one(&db.pool)
        .await?;
    Ok(id)
}

/// Upsert a track keyed on its backing `media_file_id` (UNIQUE), so a rescan of
/// the same file updates in place instead of inserting a duplicate.
async fn upsert_track(
    db: &Db,
    album_id: i64,
    file_id: i64,
    title: &str,
    track_no: Option<i64>,
    duration_secs: Option<i64>,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO tracks (album_id, media_file_id, title, track_no, duration_secs) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(media_file_id) DO UPDATE SET \
         album_id = excluded.album_id, title = excluded.title, \
         track_no = excluded.track_no, duration_secs = excluded.duration_secs",
    )
    .bind(album_id)
    .bind(file_id)
    .bind(title)
    .bind(track_no)
    .bind(duration_secs)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Delete `media_files` rows backing a track whose audio file vanished from
/// disk, restricted to healthy `prunable_roots` (a missing/unmounted music root
/// must never wipe the catalog). The delete cascades tracks; now-empty albums
/// then artists are swept. The `JOIN tracks` guarantees only audio rows are
/// touched — video `media_files` are never in scope. A swept album's art
/// goes with it ([`remove_art`]). Returns rows removed.
async fn prune_missing_music(
    db: &Db,
    prunable_roots: &[std::path::PathBuf],
    art_dir: &Path,
    images: &crate::artwork::Store,
) -> Result<usize, AppError> {
    if prunable_roots.is_empty() {
        tracing::warn!("no healthy music roots this pass; skipping music prune");
        return Ok(0);
    }
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT mf.id, mf.path FROM media_files mf JOIN tracks t ON t.media_file_id = mf.id",
    )
    .fetch_all(&db.pool)
    .await?;

    let roots = prunable_roots.to_vec();
    let missing: Vec<i64> =
        tokio::task::spawn_blocking(move || prune::missing(&roots, rows, |_, _| false))
            .await
            .map_err(|e| AppError::Internal(format!("music prune task failed: {e}")))?;

    let mut removed = 0usize;
    for id in missing {
        removed += sqlx::query("DELETE FROM media_files WHERE id = ?")
            .bind(id)
            .execute(&db.pool)
            .await?
            .rows_affected() as usize;
    }
    if removed > 0 {
        // tracks cascade via media_file_id; sweep the now-empty catalog rows.
        let albums: Vec<i64> = sqlx::query_scalar(
            "DELETE FROM albums WHERE id NOT IN (SELECT DISTINCT album_id FROM tracks) RETURNING id",
        )
        .fetch_all(&db.pool)
        .await?;
        // ponytail: a few unlinks per swept album, inline on the runtime;
        // move into spawn_blocking if a prune ever sweeps thousands at once.
        for id in albums {
            remove_art(db, art_dir, images, "album", id).await?;
        }
        sqlx::query("DELETE FROM artists WHERE id NOT IN (SELECT DISTINCT artist_id FROM albums)")
            .execute(&db.pool)
            .await?;
        tracing::info!(removed, "pruned media_files rows for deleted audio files");
    }
    Ok(removed)
}
