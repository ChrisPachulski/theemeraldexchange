//! Photo library scanning, EXIF metadata extraction, and deleted-photo pruning.

use super::*;

// ── Photo library ───────────────────────────────────────────────────────
//
// Photos never touch ffprobe or media_files: the scan stats + reads EXIF
// (kamadak-exif, pure Rust) and indexes straight into the `photos` table.
// Thumbnails are the resized WebP variants from GET /images/photo/{id}?w=
// (artwork.rs); the file endpoint serves originals.

/// Image extensions the photo scanner considers.
pub const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "tif", "tiff", "bmp",
];

pub fn is_image_file(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, ext)| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct PhotoScanReport {
    pub files_seen: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub files_removed: usize,
    pub errors: usize,
}

/// EXIF-derived photo metadata; every field best-effort.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PhotoMeta {
    pub taken_at: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

/// EXIF datetimes are `"YYYY:MM:DD HH:MM:SS"`; swap the date colons for
/// dashes and the space for `T` so the stored string sorts chronologically
/// alongside RFC3339 mtimes. Anything that doesn't look like that shape is
/// dropped rather than stored unsortable.
pub fn exif_datetime_to_sortable(raw: &str) -> Option<String> {
    let s = raw.trim();
    // The datetime itself is ASCII; a camera that wrote anything else there
    // wrote no date (and the slices below would land inside a character).
    let s = s.get(..19).filter(|d| d.is_ascii())?;
    let bytes = s.as_bytes();
    if bytes[4] != b':' || bytes[7] != b':' || bytes[10] != b' ' {
        return None;
    }
    if !s[..4].chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(format!(
        "{}-{}-{}T{}",
        &s[..4],
        &s[5..7],
        &s[8..10],
        &s[11..19]
    ))
}

/// A field's raw ASCII text, e.g. `"2023:06:14 10:20:30"` for a datetime
/// tag. Deliberately NOT `Field::display_value()`: that renders datetime
/// tags through a tag-specific formatter that swaps the spec's colon date
/// separators for dashes, a shape `exif_datetime_to_sortable` then rejected
/// — which is why `taken_at` was NULL for every photo. The reader already
/// splits on the NUL terminator, so these bytes are the bare value.
/// Non-ASCII values (the numeric dimension tags) yield `None`.
pub(super) fn exif_field_ascii(field: &exif::Field) -> Option<String> {
    match &field.value {
        exif::Value::Ascii(values) => values
            .first()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    }
}

/// Read EXIF taken-at + pixel dimensions. Blocking I/O — call inside
/// `spawn_blocking`. Any failure (no EXIF, unsupported container) → defaults.
pub fn read_photo_meta(path: &std::path::Path) -> PhotoMeta {
    let Ok(file) = std::fs::File::open(path) else {
        return PhotoMeta::default();
    };
    let mut reader = std::io::BufReader::new(file);
    let Ok(exif) = exif::Reader::new().read_from_container(&mut reader) else {
        return PhotoMeta::default();
    };
    let field_str = |tag: exif::Tag| {
        exif.get_field(tag, exif::In::PRIMARY)
            .and_then(exif_field_ascii)
    };
    let field_uint = |tag: exif::Tag| {
        exif.get_field(tag, exif::In::PRIMARY)
            .and_then(|f| f.value.get_uint(0))
            .map(i64::from)
    };
    PhotoMeta {
        taken_at: field_str(exif::Tag::DateTimeOriginal)
            .or_else(|| field_str(exif::Tag::DateTime))
            .and_then(|s| exif_datetime_to_sortable(&s)),
        width: field_uint(exif::Tag::PixelXDimension),
        height: field_uint(exif::Tag::PixelYDimension),
    }
}

/// One photo scan pass: stat-skip unchanged files, EXIF-index new/changed
/// ones, prune vanished rows under healthy roots. Empty `roots` is a no-op.
pub async fn scan_photos_once(
    db: &Db,
    roots: &[std::path::PathBuf],
    images: &crate::artwork::Store,
) -> Result<PhotoScanReport, AppError> {
    let mut report = PhotoScanReport::default();
    if roots.is_empty() {
        return Ok(report);
    }

    let roots_owned = roots.to_vec();
    let walk = tokio::task::spawn_blocking(move || {
        walk_matching_roots(&roots_owned, is_image_file, "photo")
    })
    .await
    .map_err(|e| AppError::Internal(format!("photo walk task failed: {e}")))?;
    report.files_seen = walk.files.len();
    report.errors = walk.errors;

    for file in &walk.files {
        let existing: Option<(i64, i64, String)> =
            sqlx::query_as("SELECT id, size_bytes, mtime FROM photos WHERE path = ?")
                .bind(&file.path_str)
                .fetch_optional(&db.pool)
                .await?;
        if let Some((_, prev_size, prev_mtime)) = &existing
            && *prev_size == file.size_bytes
            && *prev_mtime == file.mtime
        {
            continue;
        }
        let path = file.path.clone();
        let meta = tokio::task::spawn_blocking(move || read_photo_meta(&path))
            .await
            .unwrap_or_default();
        sqlx::query(
            "INSERT INTO photos (path, size_bytes, mtime, width, height, taken_at, scanned_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(path) DO UPDATE SET size_bytes = excluded.size_bytes, \
             mtime = excluded.mtime, width = excluded.width, height = excluded.height, \
             taken_at = excluded.taken_at, scanned_at = excluded.scanned_at",
        )
        .bind(&file.path_str)
        .bind(file.size_bytes)
        .bind(&file.mtime)
        .bind(meta.width)
        .bind(meta.height)
        .bind(&meta.taken_at)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&db.pool)
        .await?;
        if let Some((id, ..)) = existing {
            // The file changed: its placeholder and variants are stale.
            crate::artwork::invalidate(db, images, &format!("photo/{id}")).await?;
            report.files_updated += 1;
        } else {
            report.files_added += 1;
        }
    }

    // Prune vanished photos under roots that walked cleanly.
    if !walk.prunable_roots.is_empty() {
        let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, path FROM photos")
            .fetch_all(&db.pool)
            .await?;
        let roots = walk.prunable_roots.clone();
        let missing: Vec<i64> =
            tokio::task::spawn_blocking(move || prune::missing(&roots, rows, |_, _| false))
                .await
                .map_err(|e| AppError::Internal(format!("photo prune task failed: {e}")))?;
        for id in missing {
            report.files_removed += sqlx::query("DELETE FROM photos WHERE id = ?")
                .bind(id)
                .execute(&db.pool)
                .await?
                .rows_affected() as usize;
            crate::artwork::invalidate(db, images, &format!("photo/{id}")).await?;
        }
    }

    Ok(report)
}

/// [`scan_photos_once`] isolated on its own task (mirrors the other scans).
pub async fn scan_photos_isolated(
    db: Db,
    roots: Vec<std::path::PathBuf>,
    images: std::sync::Arc<crate::artwork::Store>,
) -> Result<PhotoScanReport, AppError> {
    match tokio::spawn(async move { scan_photos_once(&db, &roots, &images).await }).await {
        Ok(result) => result,
        Err(e) => Err(AppError::Internal(format!("photo scan task panicked: {e}"))),
    }
}
