//! Content marks (family filters): spans of a title a viewer may want skipped
//! or muted, the per-title analysis record, and viewers' reports about them.
//!
//! Skip or mute only: nothing here touches the film file or writes an altered
//! copy. Marks are title-scoped and shared; what a person does with them is
//! their gateway policy (`filters`). A help, not a guarantee.
//!
//! The scene detector's finds are suggestions: players are only ever sent
//! `approved` marks, and a category reads as checked only once it is automatic
//! ([`AUTO_CATEGORIES`]) or an admin has signed it off.

use super::catalog::media_exists;
use super::*;

/// Most marks one PUT may carry. A dense two-hour film is a few thousand.
pub(super) const MAX_MARKS: usize = 20_000;
/// Body limit of `PUT /content-marks`: [`MAX_MARKS`] marks with notes run past
/// the default 2 MiB JSON limit.
pub(super) const MAX_MARKS_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Most reports one member may file against one title.
const MAX_REPORTS_PER_TITLE: i64 = 200;
/// Most report rows `GET /content-reports` returns for one title.
const REPORT_LIST_LIMIT: i64 = 500;
/// 48 hours: no title is longer, and it keeps every span far from i64 overflow.
const MAX_MS: i64 = 48 * 60 * 60 * 1000;
/// How far a file's length may be from the analysed one and still be the same
/// cut of the film: the library keeps whole seconds.
const SAME_CUT_MS: i64 = 5_000_000;
const MAX_NOTE_CHARS: usize = 500;
const MAX_LABEL_CHARS: usize = 64;

const CATEGORIES: &[&str] = &["violence", "sex", "language", "flashing"];

/// Detected categories that apply without an admin's review. Violence, sex and
/// flashing stay out until the scene detector meets its target (98% of strong
/// moments caught, under 2 wrong cuts per film); measured on real films it made
/// 38 wrong cuts per film. Until then what it finds there is a suggestion.
const AUTO_CATEGORIES: &[&str] = &["language"];

fn is_auto(category: &str) -> bool {
    AUTO_CATEGORIES.contains(&category)
}

#[derive(Debug, Deserialize)]
pub struct MarkInput {
    pub category: String,
    pub level: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub action: String,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub detector: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// The analyzer's output for one title; the body of `PUT /content-marks`.
#[derive(Debug, Deserialize)]
pub struct MarksDocument {
    pub media_kind: String,
    pub media_id: i64,
    pub analyzer_version: String,
    pub duration_ms: i64,
    #[serde(default)]
    pub analysis_secs: Option<f64>,
    /// Swearing was found by listening alone, without subtitles: more is
    /// missed that way, and the player says so.
    #[serde(default)]
    pub by_ear: bool,
    /// The categories the analyzer really looked at. A category left out is
    /// "not checked", which the player says instead of implying it is clean.
    pub checked: Vec<String>,
    pub marks: Vec<MarkInput>,
}

#[derive(Debug, Deserialize)]
pub struct ManualMark {
    pub media_kind: String,
    pub media_id: i64,
    pub category: String,
    pub level: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub action: String,
}

/// An admin's decision on one mark: approve, reject or adjust it.
#[derive(Debug, Deserialize)]
pub struct MarkPatch {
    pub status: Option<String>,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub level: Option<i64>,
}

/// An admin's sign-off: these categories have been gone through.
#[derive(Debug, Deserialize)]
pub struct SignOff {
    pub media_kind: String,
    pub media_id: i64,
    pub categories: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ReviewQuery {
    pub media_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ReportInput {
    pub media_kind: String,
    pub media_id: i64,
    pub kind: String,
    pub position_ms: i64,
    #[serde(default)]
    pub category: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ReportsQuery {
    pub media_kind: Option<String>,
    pub media_id: Option<i64>,
    /// Off-mode only (local dev): who files the report. Ignored behind the gateway.
    pub sub: Option<String>,
}

fn valid_kind(kind: &str) -> bool {
    matches!(kind, "movie" | "episode")
}

const BAD_KIND: &str = "media_kind must be 'movie' or 'episode'";

/// Pure validation of one mark's span, category, level and action.
pub(super) fn validate_span(
    category: &str,
    level: i64,
    start_ms: i64,
    end_ms: i64,
    action: &str,
) -> Option<&'static str> {
    if !CATEGORIES.contains(&category) {
        return Some("category must be 'violence', 'sex', 'language' or 'flashing'");
    }
    if !(1..=3).contains(&level) {
        return Some("level must be 1, 2 or 3");
    }
    if start_ms < 0 || end_ms <= start_ms || end_ms > MAX_MS {
        return Some("require 0 <= start_ms < end_ms <= 48h");
    }
    match action {
        "skip" => None,
        "mute" if category == "language" => None,
        "mute" => Some("action 'mute' is only valid for category 'language'"),
        _ => Some("action must be 'skip' or 'mute'"),
    }
}

/// Pure validation of one analyzer mark, optional fields included.
pub(super) fn validate_mark(m: &MarkInput) -> Option<&'static str> {
    if let Some(msg) = validate_span(&m.category, m.level, m.start_ms, m.end_ms, &m.action) {
        return Some(msg);
    }
    if let Some(c) = m.confidence
        && !(0.0..=1.0).contains(&c)
    {
        return Some("confidence must be between 0 and 1");
    }
    if let Some(d) = &m.detector
        && (d.is_empty() || d.chars().count() > MAX_LABEL_CHARS)
    {
        return Some("detector must be 1 to 64 characters");
    }
    if let Some(n) = &m.note
        && n.chars().count() > MAX_NOTE_CHARS
    {
        return Some("note must be at most 500 characters");
    }
    None
}

/// Pure validation of a whole marks document.
pub(super) fn validate_document(d: &MarksDocument) -> Option<&'static str> {
    if !valid_kind(&d.media_kind) {
        return Some(BAD_KIND);
    }
    let v = d.analyzer_version.trim();
    if v.is_empty() || d.analyzer_version.chars().count() > MAX_LABEL_CHARS {
        return Some("analyzer_version must be 1 to 64 characters");
    }
    if d.duration_ms <= 0 || d.duration_ms > MAX_MS {
        return Some("duration_ms must be between 1 and 48h");
    }
    if let Some(s) = d.analysis_secs
        && !(s.is_finite() && s >= 0.0)
    {
        return Some("analysis_secs must be a non-negative number");
    }
    if d.marks.len() > MAX_MARKS {
        return Some("too many marks (limit 20000)");
    }
    if d.checked
        .iter()
        .enumerate()
        .any(|(i, c)| !CATEGORIES.contains(&c.as_str()) || d.checked[..i].contains(c))
    {
        return Some("checked must list distinct known categories");
    }
    if d.marks
        .iter()
        .any(|m| CATEGORIES.contains(&m.category.as_str()) && !d.checked.contains(&m.category))
    {
        return Some("marks may only use categories listed in checked");
    }
    d.marks.iter().find_map(validate_mark)
}

/// Pure validation of a viewer report.
pub(super) fn validate_report(r: &ReportInput) -> Option<&'static str> {
    if !valid_kind(&r.media_kind) {
        return Some(BAD_KIND);
    }
    if r.kind != "missed" && r.kind != "wrong_cut" {
        return Some("kind must be 'missed' or 'wrong_cut'");
    }
    if !(0..=MAX_MS).contains(&r.position_ms) {
        return Some("position_ms must be between 0 and 48h");
    }
    if let Some(c) = &r.category
        && !CATEGORIES.contains(&c.as_str())
    {
        return Some("category must be 'violence', 'sex', 'language' or 'flashing'");
    }
    None
}

/// Admin gate for these routes. 403, not `require_admin`'s 401: the gateway
/// reads a media-core 401 as a broken principal and answers 502.
fn admin_only(claims: Option<Extension<InternalClaims>>, state: &AppState) -> AppResult<()> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)
        .map_err(|_| AppError::Forbidden("admin role required".into()))
}

/// A stored comma-separated category list.
fn split_list(list: &str) -> Vec<&str> {
    list.split(',').filter(|c| !c.is_empty()).collect()
}

/// True when a mark already decided on covers at least half of a new one.
/// Measured on the new mark alone: rejecting one second must never hide a
/// minute-long scene later found around it.
fn already_decided(decided: (i64, i64), new: (i64, i64)) -> bool {
    let shared = decided.1.min(new.1) - decided.0.max(new.0);
    shared > 0 && shared * 2 >= new.1 - new.0
}

/// 400 for a kind this feature does not cover, 404 for a title that is gone.
async fn require_title(state: &AppState, kind: &str, id: i64) -> AppResult<()> {
    if !valid_kind(kind) {
        return Err(AppError::BadRequest(BAD_KIND.into()));
    }
    match media_exists(state, kind, id).await? {
        Some(true) => Ok(()),
        _ => Err(AppError::NotFound),
    }
}

#[derive(sqlx::FromRow)]
struct MarkRow {
    id: i64,
    category: String,
    level: i64,
    start_ms: i64,
    end_ms: i64,
    action: String,
    source: String,
    confidence: Option<f64>,
}

#[derive(sqlx::FromRow)]
struct AnalysisRow {
    analyzer_version: String,
    analyzed_at: String,
    duration_ms: i64,
    analysis_secs: Option<f64>,
    by_ear: bool,
    checked: String,
    reviewed: String,
}

async fn load_analysis(state: &AppState, kind: &str, id: i64) -> AppResult<Option<AnalysisRow>> {
    Ok(sqlx::query_as::<_, AnalysisRow>(
        "SELECT analyzer_version, analyzed_at, duration_ms, analysis_secs, by_ear, checked, reviewed \
         FROM content_analysis WHERE media_kind = ? AND media_id = ?",
    )
    .bind(kind)
    .bind(id)
    .fetch_optional(&state.db.pool)
    .await?)
}

/// Whether the title's file is no longer the one its analysis timed: a
/// replacement of another length (another cut) puts every mark elsewhere.
async fn another_cut(state: &AppState, kind: &str, id: i64, analysed_ms: i64) -> AppResult<bool> {
    let secs: Option<i64> = sqlx::query_scalar(
        "SELECT f.duration_secs FROM media_files f WHERE f.id = CASE ?1 \
         WHEN 'movie' THEN (SELECT file_id FROM movies WHERE id = ?2) \
         ELSE (SELECT file_id FROM episodes WHERE id = ?2) END",
    )
    .bind(kind)
    .bind(id)
    .fetch_optional(&state.db.pool)
    .await?
    .flatten();
    Ok(secs.is_some_and(|s| s > 0 && (s * 1000 - analysed_ms).abs() > SAME_CUT_MS))
}

/// GET the approved marks of one title, ordered by start. Readable by any
/// member: the player builds its cut plan from them, so a suggestion nobody has
/// approved is never in here. `analysis: null` means the title has not been
/// checked, which is not the same as "nothing to skip"; `checked` leaves out a
/// category whose finds still wait for an admin. A film replaced by another cut
/// reads as not checked: its marks would skip the wrong scenes.
pub(super) async fn get_content_marks(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, i64)>,
) -> AppResult<Json<Value>> {
    let analysis = load_analysis(&state, &kind, id).await?;
    if let Some(a) = &analysis
        && another_cut(&state, &kind, id, a.duration_ms).await?
    {
        return Ok(Json(json!({ "analysis": null, "items": [] })));
    }
    let rows = sqlx::query_as::<_, MarkRow>(
        "SELECT id, category, level, start_ms, end_ms, action, source, confidence \
         FROM content_marks WHERE media_kind = ? AND media_id = ? AND status = 'approved' \
         ORDER BY start_ms, end_ms, id",
    )
    .bind(&kind)
    .bind(id)
    .fetch_all(&state.db.pool)
    .await?;

    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "category": r.category,
                "level": r.level,
                "start_ms": r.start_ms,
                "end_ms": r.end_ms,
                "action": r.action,
                "source": r.source,
                "confidence": r.confidence,
            })
        })
        .collect();
    let analysis = analysis.map(|a| {
        let reviewed = split_list(&a.reviewed);
        let mut checked = split_list(&a.checked);
        checked.retain(|c| is_auto(c) || reviewed.contains(c));
        json!({
            "analyzer_version": a.analyzer_version,
            "analyzed_at": a.analyzed_at,
            "duration_ms": a.duration_ms,
            "analysis_secs": a.analysis_secs,
            "by_ear": a.by_ear,
            "checked": checked,
        })
    });
    Ok(Json(json!({ "analysis": analysis, "items": items })))
}

/// PUT the analyzer's marks document. Admin-only. In one transaction: replaces
/// the title's detected marks nobody has reviewed, and upserts its analysis row
/// with the sign-offs cleared. Manual marks and an admin's decisions survive,
/// and a new mark that finds a decided one again is dropped. `replaced` counts
/// the marks stored.
pub(super) async fn put_content_marks(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(body): Json<MarksDocument>,
) -> AppResult<Json<Value>> {
    admin_only(claims, &state)?;

    if let Some(msg) = validate_document(&body) {
        return Err(AppError::BadRequest(msg.into()));
    }
    require_title(&state, &body.media_kind, body.media_id).await?;

    let now = chrono::Utc::now().to_rfc3339();
    let mut tx = state.db.pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "DELETE FROM content_marks WHERE media_kind = ? AND media_id = ? \
         AND source = 'detected' AND reviewed_at IS NULL",
    )
    .bind(&body.media_kind)
    .bind(body.media_id)
    .execute(&mut *tx)
    .await?;
    let decided: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT category, start_ms, end_ms FROM content_marks \
         WHERE media_kind = ? AND media_id = ? AND source = 'detected'",
    )
    .bind(&body.media_kind)
    .bind(body.media_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut stored = 0usize;
    for m in &body.marks {
        if decided.iter().any(|(category, start, end)| {
            *category == m.category && already_decided((*start, *end), (m.start_ms, m.end_ms))
        }) {
            continue;
        }
        stored += 1;
        sqlx::query(
            "INSERT INTO content_marks \
             (media_kind, media_id, category, level, start_ms, end_ms, action, source, \
              confidence, detector, note, status, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, 'detected', ?, ?, ?, ?, ?)",
        )
        .bind(&body.media_kind)
        .bind(body.media_id)
        .bind(&m.category)
        .bind(m.level)
        .bind(m.start_ms)
        .bind(m.end_ms)
        .bind(&m.action)
        .bind(m.confidence)
        .bind(&m.detector)
        .bind(&m.note)
        .bind(if is_auto(&m.category) {
            "approved"
        } else {
            "suggested"
        })
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT INTO content_analysis \
         (media_kind, media_id, analyzer_version, analyzed_at, duration_ms, analysis_secs, by_ear, checked) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(media_kind, media_id) DO UPDATE SET \
         analyzer_version = excluded.analyzer_version, analyzed_at = excluded.analyzed_at, \
         duration_ms = excluded.duration_ms, analysis_secs = excluded.analysis_secs, \
         by_ear = excluded.by_ear, checked = excluded.checked, reviewed = ''",
    )
    .bind(&body.media_kind)
    .bind(body.media_id)
    .bind(&body.analyzer_version)
    .bind(&now)
    .bind(body.duration_ms)
    .bind(body.analysis_secs)
    .bind(body.by_ear)
    .bind(body.checked.join(","))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(Json(json!({ "ok": true, "replaced": stored })))
}

/// POST one hand-placed mark. Admin-only; it outlives every re-analysis.
pub(super) async fn post_manual_mark(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(body): Json<ManualMark>,
) -> AppResult<Json<Value>> {
    admin_only(claims, &state)?;

    if let Some(msg) = validate_span(
        &body.category,
        body.level,
        body.start_ms,
        body.end_ms,
        &body.action,
    ) {
        return Err(AppError::BadRequest(msg.into()));
    }
    require_title(&state, &body.media_kind, body.media_id).await?;

    let id = sqlx::query(
        "INSERT INTO content_marks \
         (media_kind, media_id, category, level, start_ms, end_ms, action, source, status, \
          created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'manual', 'approved', ?)",
    )
    .bind(&body.media_kind)
    .bind(body.media_id)
    .bind(&body.category)
    .bind(body.level)
    .bind(body.start_ms)
    .bind(body.end_ms)
    .bind(&body.action)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&state.db.pool)
    .await?
    .last_insert_rowid();

    Ok(Json(json!({ "ok": true, "id": id })))
}

/// A mark as the review screen sees it: every status, detector and note too.
#[derive(sqlx::FromRow)]
struct ReviewRow {
    id: i64,
    media_kind: String,
    media_id: i64,
    category: String,
    level: i64,
    start_ms: i64,
    end_ms: i64,
    action: String,
    source: String,
    confidence: Option<f64>,
    detector: Option<String>,
    note: Option<String>,
    status: String,
}

impl ReviewRow {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "category": self.category,
            "level": self.level,
            "start_ms": self.start_ms,
            "end_ms": self.end_ms,
            "action": self.action,
            "source": self.source,
            "confidence": self.confidence,
            "detector": self.detector,
            "note": self.note,
            "status": self.status,
        })
    }
}

const REVIEW_COLUMNS: &str = "id, media_kind, media_id, category, level, start_ms, end_ms, \
                              action, source, confidence, detector, note, status";

/// What a title is called in the review list ("Show S01E02 · Name" for an
/// episode). `a` is the row that names the title.
const TITLE_SQL: &str = "CASE a.media_kind \
     WHEN 'movie' THEN (SELECT m.title FROM movies m WHERE m.id = a.media_id) \
     ELSE (SELECT s.title || printf(' S%02dE%02d', e.season, e.episode) \
                  || COALESCE(' · ' || e.title, '') \
           FROM episodes e JOIN shows s ON s.id = e.show_id WHERE e.id = a.media_id) END";

#[derive(sqlx::FromRow)]
struct ReviewFilm {
    media_kind: String,
    media_id: i64,
    title: String,
    suggested: i64,
    approved: i64,
    rejected: i64,
    checked: String,
    reviewed: String,
    analyzed_at: String,
}

impl ReviewFilm {
    /// 0 has suggestions waiting, 1 only lacks a sign-off, 2 is done.
    fn rank(&self) -> u8 {
        let reviewed = split_list(&self.reviewed);
        if self.suggested > 0 {
            0
        } else if split_list(&self.checked)
            .iter()
            .any(|c| !is_auto(c) && !reviewed.contains(c))
        {
            1
        } else {
            2
        }
    }
}

/// GET the analyzed titles an admin can review, the ones still needing it
/// first. Admin-only. `media_kind` narrows it; `auto` names the categories that
/// need no review.
pub(super) async fn get_review_films(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<ReviewQuery>,
) -> AppResult<Json<Value>> {
    admin_only(claims, &state)?;

    let kind = q.media_kind.filter(|k| !k.is_empty());
    if let Some(k) = &kind
        && !valid_kind(k)
    {
        return Err(AppError::BadRequest(BAD_KIND.into()));
    }
    let mut films = sqlx::query_as::<_, ReviewFilm>(sqlx::AssertSqlSafe(format!(
        "SELECT * FROM (SELECT a.media_kind, a.media_id, {TITLE_SQL} AS title, \
           COALESCE(SUM(c.status = 'suggested'), 0) AS suggested, \
           COALESCE(SUM(c.status = 'approved'), 0) AS approved, \
           COALESCE(SUM(c.status = 'rejected'), 0) AS rejected, \
           a.checked, a.reviewed, a.analyzed_at \
         FROM content_analysis a \
         LEFT JOIN content_marks c ON c.media_kind = a.media_kind AND c.media_id = a.media_id \
         WHERE (?1 IS NULL OR a.media_kind = ?1) \
         GROUP BY a.media_kind, a.media_id) \
         WHERE title IS NOT NULL \
         ORDER BY analyzed_at DESC, media_kind, media_id"
    )))
    .bind(&kind)
    .fetch_all(&state.db.pool)
    .await?;
    films.sort_by_key(ReviewFilm::rank);
    let films: Vec<Value> = films
        .iter()
        .map(|f| {
            json!({
                "media_kind": f.media_kind,
                "media_id": f.media_id,
                "title": f.title,
                "suggested": f.suggested,
                "approved": f.approved,
                "rejected": f.rejected,
                "checked": split_list(&f.checked),
                "reviewed": split_list(&f.reviewed),
                "analyzed_at": f.analyzed_at,
            })
        })
        .collect();
    Ok(Json(json!({ "auto": AUTO_CATEGORIES, "films": films })))
}

/// GET every mark of one title whatever its status, with the raw `checked` and
/// `reviewed` in `analysis`. Admin-only.
pub(super) async fn get_title_review(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path((kind, media_id)): Path<(String, i64)>,
) -> AppResult<Json<Value>> {
    admin_only(claims, &state)?;

    require_title(&state, &kind, media_id).await?;
    let title: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {TITLE_SQL} FROM (SELECT ? AS media_kind, ? AS media_id) a"
    )))
    .bind(&kind)
    .bind(media_id)
    .fetch_one(&state.db.pool)
    .await?;
    let analysis = load_analysis(&state, &kind, media_id).await?;
    let rows = sqlx::query_as::<_, ReviewRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {REVIEW_COLUMNS} FROM content_marks WHERE media_kind = ? AND media_id = ? \
         ORDER BY start_ms, end_ms, id"
    )))
    .bind(&kind)
    .bind(media_id)
    .fetch_all(&state.db.pool)
    .await?;
    let analysis = analysis.map(|a| {
        json!({
            "analyzer_version": a.analyzer_version,
            "analyzed_at": a.analyzed_at,
            "duration_ms": a.duration_ms,
            "analysis_secs": a.analysis_secs,
            "by_ear": a.by_ear,
            "checked": split_list(&a.checked),
            "reviewed": split_list(&a.reviewed),
        })
    });
    Ok(Json(json!({
        "title": title,
        "auto": AUTO_CATEGORIES,
        "analysis": analysis,
        "items": rows.iter().map(ReviewRow::to_json).collect::<Vec<_>>(),
    })))
}

/// PUT one mark: approve, reject or adjust it. Admin-only; 404 when it is gone.
/// Sending it back to `suggested` undoes the decision, and with it the
/// category's sign-off, so a category never reads as checked with a suggestion
/// waiting.
pub(super) async fn put_content_mark(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<i64>,
    Json(patch): Json<MarkPatch>,
) -> AppResult<Json<Value>> {
    admin_only(claims, &state)?;

    if let Some(s) = &patch.status
        && !matches!(s.as_str(), "suggested" | "approved" | "rejected")
    {
        return Err(AppError::BadRequest(
            "status must be 'suggested', 'approved' or 'rejected'".into(),
        ));
    }
    let undecide = patch.status.as_deref() == Some("suggested");
    if patch.status.is_none()
        && patch.start_ms.is_none()
        && patch.end_ms.is_none()
        && patch.level.is_none()
    {
        return Err(AppError::BadRequest(
            "one of status, start_ms, end_ms or level is required".into(),
        ));
    }

    let mut tx = state.db.pool.begin_with("BEGIN IMMEDIATE").await?;
    let mut mark = sqlx::query_as::<_, ReviewRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {REVIEW_COLUMNS} FROM content_marks WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AppError::NotFound)?;
    mark.level = patch.level.unwrap_or(mark.level);
    mark.start_ms = patch.start_ms.unwrap_or(mark.start_ms);
    mark.end_ms = patch.end_ms.unwrap_or(mark.end_ms);
    mark.status = patch.status.unwrap_or(mark.status);
    if let Some(msg) = validate_span(
        &mark.category,
        mark.level,
        mark.start_ms,
        mark.end_ms,
        &mark.action,
    ) {
        return Err(AppError::BadRequest(msg.into()));
    }
    if mark.source == "manual" && mark.status != "approved" {
        return Err(AppError::BadRequest(
            "a manual mark is always approved; delete it instead".into(),
        ));
    }

    let reviewed_at = (!undecide).then(|| chrono::Utc::now().to_rfc3339());
    sqlx::query(
        "UPDATE content_marks SET status = ?, start_ms = ?, end_ms = ?, level = ?, \
         reviewed_at = ? WHERE id = ?",
    )
    .bind(&mark.status)
    .bind(mark.start_ms)
    .bind(mark.end_ms)
    .bind(mark.level)
    .bind(reviewed_at)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if mark.status == "suggested" {
        let reviewed: Option<String> = sqlx::query_scalar(
            "SELECT reviewed FROM content_analysis WHERE media_kind = ? AND media_id = ?",
        )
        .bind(&mark.media_kind)
        .bind(mark.media_id)
        .fetch_optional(&mut *tx)
        .await?;
        let mut left = split_list(reviewed.as_deref().unwrap_or_default());
        left.retain(|c| *c != mark.category);
        set_reviewed(&mut tx, &mark.media_kind, mark.media_id, &left).await?;
    }
    tx.commit().await?;

    Ok(Json(json!({ "ok": true, "mark": mark.to_json() })))
}

async fn set_reviewed(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    kind: &str,
    id: i64,
    reviewed: &[&str],
) -> AppResult<()> {
    sqlx::query("UPDATE content_analysis SET reviewed = ? WHERE media_kind = ? AND media_id = ?")
        .bind(reviewed.join(","))
        .bind(kind)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// POST a sign-off: an admin has gone through these categories of a title, so
/// players may call them checked. Admin-only. 409 while any mark in them is
/// still a suggestion, 400 for a category the analyzer did not look at.
pub(super) async fn post_reviewed(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(body): Json<SignOff>,
) -> AppResult<Json<Value>> {
    admin_only(claims, &state)?;

    if body.categories.is_empty() {
        return Err(AppError::BadRequest(
            "categories must name at least one".into(),
        ));
    }
    require_title(&state, &body.media_kind, body.media_id).await?;

    let mut tx = state.db.pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT checked, reviewed FROM content_analysis WHERE media_kind = ? AND media_id = ?",
    )
    .bind(&body.media_kind)
    .bind(body.media_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (checked, reviewed) = row.unwrap_or_default();
    let checked = split_list(&checked);
    if !body
        .categories
        .iter()
        .all(|c| checked.contains(&c.as_str()))
    {
        return Err(AppError::BadRequest(
            "this title was not checked for one of those categories".into(),
        ));
    }
    let waiting: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT category FROM content_marks \
         WHERE media_kind = ? AND media_id = ? AND status = 'suggested'",
    )
    .bind(&body.media_kind)
    .bind(body.media_id)
    .fetch_all(&mut *tx)
    .await?;
    if waiting.iter().any(|c| body.categories.contains(c)) {
        return Err(AppError::Conflict(
            "suggestions in this category are still waiting for a decision".into(),
        ));
    }
    let before = split_list(&reviewed);
    let after: Vec<&str> = CATEGORIES
        .iter()
        .copied()
        .filter(|c| before.contains(c) || body.categories.iter().any(|b| b == c))
        .collect();
    set_reviewed(&mut tx, &body.media_kind, body.media_id, &after).await?;
    tx.commit().await?;

    Ok(Json(json!({ "ok": true, "reviewed": after })))
}

/// DELETE one mark by id, detected or manual. Admin-only; 404 when it is gone.
pub(super) async fn delete_content_mark(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    admin_only(claims, &state)?;

    let res = sqlx::query("DELETE FROM content_marks WHERE id = ?")
        .bind(id)
        .execute(&state.db.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    Ok(Json(json!({ "ok": true })))
}

/// POST a viewer's report ("missed one" / "that cut was wrong"). Any member;
/// stored under the caller's own sub, never one the body names.
pub(super) async fn post_content_report(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<ReportsQuery>,
    Json(body): Json<ReportInput>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;

    if let Some(msg) = validate_report(&body) {
        return Err(AppError::BadRequest(msg.into()));
    }
    require_title(&state, &body.media_kind, body.media_id).await?;

    let filed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM content_reports WHERE sub = ? AND media_kind = ? AND media_id = ?",
    )
    .bind(&sub)
    .bind(&body.media_kind)
    .bind(body.media_id)
    .fetch_one(&state.db.pool)
    .await?;
    if filed >= MAX_REPORTS_PER_TITLE {
        return Err(AppError::BadRequest(
            "report limit reached for this title".into(),
        ));
    }

    sqlx::query(
        "INSERT INTO content_reports \
         (sub, media_kind, media_id, kind, position_ms, category, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&sub)
    .bind(&body.media_kind)
    .bind(body.media_id)
    .bind(&body.kind)
    .bind(body.position_ms)
    .bind(&body.category)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&state.db.pool)
    .await?;

    Ok(Json(json!({ "ok": true })))
}

#[derive(sqlx::FromRow)]
struct ReportRow {
    id: i64,
    sub: String,
    kind: String,
    position_ms: i64,
    category: Option<String>,
    created_at: String,
}

#[derive(sqlx::FromRow)]
struct FilmCounts {
    media_kind: String,
    media_id: i64,
    missed: i64,
    wrong_cut: i64,
}

const COUNTS: &str = "COALESCE(SUM(kind = 'missed'), 0) AS missed, \
                      COALESCE(SUM(kind = 'wrong_cut'), 0) AS wrong_cut";

/// GET reports. Admin-only. With `media_kind` + `media_id`: that title's
/// totals and newest reports. Without `media_id`: counts per reported title.
pub(super) async fn get_content_reports(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<ReportsQuery>,
) -> AppResult<Json<Value>> {
    admin_only(claims, &state)?;

    let kind = q.media_kind.filter(|k| !k.is_empty());
    if let Some(k) = &kind
        && !valid_kind(k)
    {
        return Err(AppError::BadRequest(BAD_KIND.into()));
    }

    let Some(media_id) = q.media_id else {
        let films = sqlx::query_as::<_, FilmCounts>(sqlx::AssertSqlSafe(format!(
            "SELECT media_kind, media_id, {COUNTS} FROM content_reports \
             WHERE (?1 IS NULL OR media_kind = ?1) \
             GROUP BY media_kind, media_id \
             ORDER BY COUNT(*) DESC, media_kind, media_id"
        )))
        .bind(&kind)
        .fetch_all(&state.db.pool)
        .await?;
        let films: Vec<Value> = films
            .iter()
            .map(|f| {
                json!({
                    "media_kind": f.media_kind,
                    "media_id": f.media_id,
                    "missed": f.missed,
                    "wrong_cut": f.wrong_cut,
                })
            })
            .collect();
        return Ok(Json(json!({ "films": films })));
    };

    let kind =
        kind.ok_or_else(|| AppError::BadRequest("media_kind required with media_id".into()))?;
    let (missed, wrong_cut): (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COUNTS} FROM content_reports WHERE media_kind = ? AND media_id = ?"
    )))
    .bind(&kind)
    .bind(media_id)
    .fetch_one(&state.db.pool)
    .await?;
    let rows = sqlx::query_as::<_, ReportRow>(
        "SELECT id, sub, kind, position_ms, category, created_at FROM content_reports \
         WHERE media_kind = ? AND media_id = ? ORDER BY id DESC LIMIT ?",
    )
    .bind(&kind)
    .bind(media_id)
    .bind(REPORT_LIST_LIMIT)
    .fetch_all(&state.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "sub": r.sub,
                "kind": r.kind,
                "position_ms": r.position_ms,
                "category": r.category,
                "created_at": r.created_at,
            })
        })
        .collect();
    Ok(Json(
        json!({ "missed": missed, "wrong_cut": wrong_cut, "items": items }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;

    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    fn mark(category: &str, level: i64, start: i64, end: i64, action: &str) -> MarkInput {
        MarkInput {
            category: category.into(),
            level,
            start_ms: start,
            end_ms: end,
            action: action.into(),
            confidence: None,
            detector: None,
            note: None,
        }
    }

    fn doc(marks: Vec<MarkInput>) -> MarksDocument {
        MarksDocument {
            media_kind: "movie".into(),
            media_id: 1,
            analyzer_version: "0.1.0".into(),
            duration_ms: 3_600_000,
            analysis_secs: Some(812.4),
            by_ear: false,
            checked: CATEGORIES.iter().map(|c| c.to_string()).collect(),
            marks,
        }
    }

    #[test]
    fn validate_mark_rules() {
        assert!(validate_mark(&mark("violence", 3, 61_200, 75_840, "skip")).is_none());
        assert!(validate_mark(&mark("language", 1, 0, 400, "mute")).is_none());
        assert!(validate_mark(&mark("language", 2, 0, 400, "skip")).is_none());
        assert!(validate_mark(&mark("gore", 3, 0, 400, "skip")).is_some());
        assert!(validate_mark(&mark("sex", 0, 0, 400, "skip")).is_some());
        assert!(validate_mark(&mark("sex", 4, 0, 400, "skip")).is_some());
        assert!(validate_mark(&mark("sex", 2, -1, 400, "skip")).is_some());
        assert!(validate_mark(&mark("sex", 2, 400, 400, "skip")).is_some());
        assert!(validate_mark(&mark("sex", 2, 0, MAX_MS + 1, "skip")).is_some());
        assert!(validate_mark(&mark("sex", 2, 0, i64::MAX, "skip")).is_some());
        assert!(validate_mark(&mark("sex", 2, 0, 400, "blur")).is_some());
        // Muting is a language-only action: the picture would still play.
        assert!(validate_mark(&mark("violence", 2, 0, 400, "mute")).is_some());
        assert!(validate_mark(&mark("flashing", 3, 0, 400, "mute")).is_some());

        let with = |f: fn(&mut MarkInput)| {
            let mut m = mark("violence", 2, 0, 400, "skip");
            f(&mut m);
            validate_mark(&m)
        };
        assert!(with(|m| m.confidence = Some(0.91)).is_none());
        assert!(with(|m| m.confidence = Some(1.01)).is_some());
        assert!(with(|m| m.confidence = Some(-0.1)).is_some());
        assert!(with(|m| m.confidence = Some(f64::NAN)).is_some());
        assert!(with(|m| m.detector = Some("clip-zs".into())).is_none());
        assert!(with(|m| m.detector = Some(String::new())).is_some());
        assert!(with(|m| m.detector = Some("d".repeat(65))).is_some());
        assert!(with(|m| m.note = Some("n".repeat(500))).is_none());
        assert!(with(|m| m.note = Some("n".repeat(501))).is_some());
    }

    #[test]
    fn validate_document_rules() {
        assert!(validate_document(&doc(vec![])).is_none());
        assert!(validate_document(&doc(vec![mark("sex", 1, 0, 9, "skip")])).is_none());
        assert!(validate_document(&doc(vec![mark("sex", 9, 0, 9, "skip")])).is_some());

        let with = |f: fn(&mut MarksDocument)| {
            let mut d = doc(vec![]);
            f(&mut d);
            validate_document(&d)
        };
        assert!(with(|d| d.media_kind = "track".into()).is_some());
        assert!(with(|d| d.analyzer_version = "  ".into()).is_some());
        assert!(with(|d| d.analyzer_version = "v".repeat(65)).is_some());
        assert!(with(|d| d.duration_ms = 0).is_some());
        assert!(with(|d| d.duration_ms = MAX_MS + 1).is_some());
        // A mark in a category not listed, an unknown or a repeated category.
        assert!(with(|d| d.checked.clear()).is_none());
        let mut unlisted = doc(vec![mark("sex", 1, 0, 9, "skip")]);
        unlisted.checked = vec!["violence".into()];
        assert!(validate_document(&unlisted).is_some());
        assert!(with(|d| d.checked.push("gore".into())).is_some());
        assert!(with(|d| d.checked.push("sex".into())).is_some());
        assert!(with(|d| d.analysis_secs = None).is_none());
        assert!(with(|d| d.analysis_secs = Some(-1.0)).is_some());
        assert!(with(|d| d.analysis_secs = Some(f64::INFINITY)).is_some());

        let many = |n: usize| doc((0..n).map(|_| mark("sex", 1, 0, 9, "skip")).collect());
        assert!(validate_document(&many(MAX_MARKS)).is_none());
        assert!(validate_document(&many(MAX_MARKS + 1)).is_some());
    }

    #[test]
    fn validate_report_rules() {
        let rep = |kind: &str, pos: i64, category: Option<&str>| ReportInput {
            media_kind: "movie".into(),
            media_id: 1,
            kind: kind.into(),
            position_ms: pos,
            category: category.map(String::from),
        };
        assert!(validate_report(&rep("missed", 0, None)).is_none());
        assert!(validate_report(&rep("wrong_cut", 90_000, Some("violence"))).is_none());
        assert!(validate_report(&rep("other", 0, None)).is_some());
        assert!(validate_report(&rep("missed", -1, None)).is_some());
        assert!(validate_report(&rep("missed", MAX_MS + 1, None)).is_some());
        assert!(validate_report(&rep("missed", 0, Some("gore"))).is_some());
        let mut bad_kind = rep("missed", 0, None);
        bad_kind.media_kind = "track".into();
        assert!(validate_report(&bad_kind).is_some());
    }

    async fn seed_movie(state: &AppState, path: &str) -> i64 {
        let file_id = seed_media_file(state, path).await;
        seed_movie_for_file(state, file_id).await
    }

    fn sample(movie_id: i64) -> Value {
        json!({
            "media_kind": "movie", "media_id": movie_id, "analyzer_version": "0.1.0",
            "duration_ms": 3_600_000, "analysis_secs": 812.4,
            "checked": ["violence", "sex", "language", "flashing"],
            "marks": [
                { "category": "language", "level": 2, "start_ms": 90_000, "end_ms": 90_400,
                  "action": "mute", "confidence": 0.8, "detector": "asr" },
                { "category": "violence", "level": 3, "start_ms": 61_200, "end_ms": 75_840,
                  "action": "skip", "confidence": 0.91, "detector": "clip-zs",
                  "note": "optional short text" }
            ]
        })
    }

    async fn call(
        app: &axum::Router,
        method: &str,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let uri = format!("/api/media{path}");
        let request = if method == "GET" {
            req("GET", uri)
        } else {
            json_req(method, uri, body.to_string())
        };
        let res = app.clone().oneshot(request).await.unwrap();
        (res.status(), body_json(res).await)
    }

    fn put_doc(movie_id: i64, marks: &[(&str, i64, i64)]) -> Value {
        let mut d = sample(movie_id);
        d["marks"] = marks
            .iter()
            .map(|(category, start, end)| {
                json!({ "category": category, "level": 3, "start_ms": start, "end_ms": end,
                        "action": "skip" })
            })
            .collect();
        d
    }

    async fn review(app: &axum::Router, movie_id: i64) -> Value {
        let path = format!("/content-marks/review/movie/{movie_id}");
        let (status, v) = call(app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        v
    }

    /// `(category, start_ms, status)` of every mark an admin sees.
    async fn statuses(app: &axum::Router, movie_id: i64) -> Vec<(String, i64, String)> {
        review(app, movie_id).await["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                let text = |k: &str| m[k].as_str().unwrap().to_string();
                (
                    text("category"),
                    m["start_ms"].as_i64().unwrap(),
                    text("status"),
                )
            })
            .collect()
    }

    /// The id of the mark starting at `start_ms`.
    async fn id_at(app: &axum::Router, movie_id: i64, start_ms: i64) -> i64 {
        review(app, movie_id).await["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["start_ms"] == start_ms)
            .unwrap()["id"]
            .as_i64()
            .unwrap()
    }

    async fn approve_all(app: &axum::Router, movie_id: i64) {
        for m in review(app, movie_id).await["items"].as_array().unwrap() {
            if m["status"] == "suggested" {
                let path = format!("/content-marks/{}", m["id"]);
                let (status, _) = call(app, "PUT", &path, json!({ "status": "approved" })).await;
                assert_eq!(status, StatusCode::OK);
            }
        }
        let body = json!({ "media_kind": "movie", "media_id": movie_id,
                           "categories": ["violence", "sex", "flashing"] });
        let (status, _) = call(app, "POST", "/content-marks/reviewed", body).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn a_decision_covers_half_of_the_new_span_or_does_not_count() {
        assert!(already_decided((0, 10), (5, 15)));
        assert!(!already_decided((0, 10), (6, 16)));
        assert!(already_decided((0, 100), (40, 44)));
        // A small decision inside a long new scene says nothing about it.
        assert!(!already_decided((40, 44), (0, 100)));
        assert!(!already_decided((0, 10), (10, 20)));
        assert!(!already_decided((0, 10), (30, 40)));
        assert!(already_decided((0, 1), (0, 1)));
    }

    #[tokio::test]
    async fn only_approved_marks_and_reviewed_categories_reach_a_player() {
        let state = test_state().await;
        let movie_id = seed_movie(&state, "/lib/review.mp4").await;
        let app = crate::build_router(state);
        let get = format!("/content-marks/movie/{movie_id}");
        let doc = put_doc(
            movie_id,
            &[
                ("violence", 1_000, 5_000),
                ("violence", 20_000, 25_000),
                ("sex", 40_000, 50_000),
                ("language", 60_000, 60_400),
            ],
        );
        assert_eq!(
            call(&app, "PUT", "/content-marks", doc).await.0,
            StatusCode::OK
        );

        let (_, seen) = call(&app, "GET", &get, Value::Null).await;
        assert_eq!(seen["items"].as_array().unwrap().len(), 1);
        assert_eq!(seen["analysis"]["checked"], json!(["language"]));

        // The admin sees everything, with the raw lists.
        let v = review(&app, movie_id).await;
        assert_eq!(
            v["analysis"]["checked"],
            json!(["violence", "sex", "language", "flashing"])
        );
        assert_eq!(v["analysis"]["reviewed"], json!([]));
        assert!(v["title"].is_string());
        for key in ["status", "detector", "note", "confidence"] {
            assert!(v["items"][0].as_object().unwrap().contains_key(key));
        }

        let first = id_at(&app, movie_id, 1_000).await;
        let second = id_at(&app, movie_id, 20_000).await;
        let mark = |id: i64| format!("/content-marks/{id}");
        let sign_off = |categories: Value| json!({ "media_kind": "movie", "media_id": movie_id, "categories": categories });

        // Approve with an adjustment, reject the other: only the first plays.
        let patch = json!({ "status": "approved", "start_ms": 1_500, "end_ms": 4_000, "level": 2 });
        let (status, v) = call(&app, "PUT", &mark(first), patch).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["mark"]["status"], "approved");
        // One suggestion is still waiting: no sign-off yet.
        let (status, _) = call(
            &app,
            "POST",
            "/content-marks/reviewed",
            sign_off(json!(["violence"])),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = call(&app, "PUT", &mark(second), json!({ "status": "rejected" })).await;
        assert_eq!(status, StatusCode::OK);
        let (_, seen) = call(&app, "GET", &get, Value::Null).await;
        let items = seen["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["start_ms"], 1_500);
        assert_eq!(items[0]["end_ms"], 4_000);
        assert_eq!(items[0]["level"], 2);
        // Decided but not signed off is still "not checked".
        assert_eq!(seen["analysis"]["checked"], json!(["language"]));

        // One refused category refuses the lot.
        let (status, _) = call(
            &app,
            "POST",
            "/content-marks/reviewed",
            sign_off(json!(["violence", "sex"])),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            review(&app, movie_id).await["analysis"]["reviewed"],
            json!([])
        );
        let (status, v) = call(
            &app,
            "POST",
            "/content-marks/reviewed",
            sign_off(json!(["flashing", "violence"])),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["reviewed"], json!(["violence", "flashing"]));
        let (_, seen) = call(&app, "GET", &get, Value::Null).await;
        assert_eq!(
            seen["analysis"]["checked"],
            json!(["violence", "language", "flashing"])
        );

        // Undoing a decision takes the sign-off back with it.
        let (status, _) = call(&app, "PUT", &mark(second), json!({ "status": "suggested" })).await;
        assert_eq!(status, StatusCode::OK);
        let (_, seen) = call(&app, "GET", &get, Value::Null).await;
        assert_eq!(seen["analysis"]["checked"], json!(["language", "flashing"]));
    }

    #[tokio::test]
    async fn reanalysis_keeps_decisions_and_clears_sign_offs() {
        let state = test_state().await;
        let movie_id = seed_movie(&state, "/lib/again.mp4").await;
        let app = crate::build_router(state);
        let first = put_doc(
            movie_id,
            &[
                ("violence", 10_000, 20_000),
                ("violence", 30_000, 40_000),
                ("violence", 50_000, 60_000),
                ("language", 70_000, 70_400),
            ],
        );
        call(&app, "PUT", "/content-marks", first).await;
        for (start, status) in [(10_000, "approved"), (30_000, "rejected")] {
            let path = format!("/content-marks/{}", id_at(&app, movie_id, start).await);
            call(&app, "PUT", &path, json!({ "status": status })).await;
        }
        let body = json!({ "media_kind": "movie", "media_id": movie_id, "categories": ["sex"] });
        assert_eq!(
            call(&app, "POST", "/content-marks/reviewed", body).await.0,
            StatusCode::OK
        );

        let again = put_doc(
            movie_id,
            &[
                // Found again, and found again shifted by just half: dropped.
                ("violence", 10_500, 20_500),
                ("violence", 35_000, 45_000),
                // Less than half shared, and another category: new suggestions.
                ("violence", 16_000, 26_000),
                ("sex", 30_000, 40_000),
                // The undecided one and the automatic one are replaced.
                ("violence", 51_000, 61_000),
                ("language", 71_000, 71_400),
            ],
        );
        let (status, v) = call(&app, "PUT", "/content-marks", again).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["replaced"], 4);
        let row = |c: &str, start: i64, s: &str| (c.to_string(), start, s.to_string());
        assert_eq!(
            statuses(&app, movie_id).await,
            [
                row("violence", 10_000, "approved"),
                row("violence", 16_000, "suggested"),
                row("violence", 30_000, "rejected"),
                row("sex", 30_000, "suggested"),
                row("violence", 51_000, "suggested"),
                row("language", 71_000, "approved"),
            ]
        );
        assert_eq!(
            review(&app, movie_id).await["analysis"]["reviewed"],
            json!([])
        );
        // The approved scene keeps applying although its sign-off is gone.
        let get = format!("/content-marks/movie/{movie_id}");
        let (_, seen) = call(&app, "GET", &get, Value::Null).await;
        assert_eq!(seen["items"].as_array().unwrap().len(), 2);
        assert_eq!(seen["analysis"]["checked"], json!(["language"]));
        // Left out of a document it is false; a later analysis can set it.
        assert_eq!(seen["analysis"]["by_ear"], false);
        let mut heard = put_doc(movie_id, &[]);
        heard["by_ear"] = json!(true);
        call(&app, "PUT", "/content-marks", heard).await;
        let (_, now) = call(&app, "GET", &get, Value::Null).await;
        assert_eq!(now["analysis"]["by_ear"], true);
    }

    #[tokio::test]
    async fn review_edits_are_validated_and_the_film_list_puts_work_first() {
        let state = test_state().await;
        let done = seed_movie(&state, "/lib/done.mp4").await;
        let unsigned = seed_movie(&state, "/lib/unsigned.mp4").await;
        let waiting = seed_movie(&state, "/lib/waiting.mp4").await;
        let app = crate::build_router(state);
        call(
            &app,
            "PUT",
            "/content-marks",
            put_doc(waiting, &[("violence", 0, 9_000)]),
        )
        .await;
        call(&app, "PUT", "/content-marks", put_doc(unsigned, &[])).await;
        call(
            &app,
            "PUT",
            "/content-marks",
            put_doc(done, &[("sex", 0, 9_000)]),
        )
        .await;
        approve_all(&app, done).await;

        let (status, v) = call(&app, "GET", "/content-marks/review", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let films = v["films"].as_array().unwrap();
        let ids: Vec<i64> = films
            .iter()
            .map(|f| f["media_id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, [waiting, unsigned, done]);
        assert_eq!(films[0]["suggested"], 1);
        assert_eq!(films[2]["approved"], 1);
        assert_eq!(films[2]["reviewed"], json!(["violence", "sex", "flashing"]));
        assert!(films[0]["title"].is_string() && films[0]["analyzed_at"].is_string());
        let (_, v) = call(
            &app,
            "GET",
            "/content-marks/review?media_kind=episode",
            Value::Null,
        )
        .await;
        assert_eq!(v, json!({ "auto": ["language"], "films": [] }));

        let id = id_at(&app, waiting, 0).await;
        let path = format!("/content-marks/{id}");
        for bad in [
            json!({}),
            json!({ "status": "maybe" }),
            json!({ "level": 4 }),
            json!({ "start_ms": 9_000 }),
            json!({ "end_ms": 0 }),
        ] {
            let (status, _) = call(&app, "PUT", &path, bad.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }
        assert_eq!(
            statuses(&app, waiting).await,
            [("violence".to_string(), 0, "suggested".to_string())]
        );
        let (status, _) = call(&app, "PUT", "/content-marks/9999", json!({ "level": 1 })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A manual mark is approved by nature.
        let manual = json!({ "media_kind": "movie", "media_id": waiting, "category": "sex",
                             "level": 2, "start_ms": 100, "end_ms": 900, "action": "skip" });
        let (_, v) = call(&app, "POST", "/content-marks/manual", manual).await;
        let path = format!("/content-marks/{}", v["id"]);
        let (status, _) = call(&app, "PUT", &path, json!({ "status": "rejected" })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(&app, "PUT", &path, json!({ "end_ms": 950 })).await;
        assert_eq!(status, StatusCode::OK);

        // Sign-off: only categories the analyzer looked at, of a known title.
        let mut narrow = put_doc(unsigned, &[]);
        narrow["checked"] = json!(["violence"]);
        call(&app, "PUT", "/content-marks", narrow).await;
        for (id, categories, want) in [
            (unsigned, json!(["sex"]), StatusCode::BAD_REQUEST),
            (unsigned, json!(["gore"]), StatusCode::BAD_REQUEST),
            (unsigned, json!([]), StatusCode::BAD_REQUEST),
            (9999, json!(["violence"]), StatusCode::NOT_FOUND),
            (unsigned, json!(["violence"]), StatusCode::OK),
        ] {
            let body = json!({ "media_kind": "movie", "media_id": id, "categories": categories });
            let (status, _) = call(&app, "POST", "/content-marks/reviewed", body).await;
            assert_eq!(status, want, "{categories}");
        }
        for (path, want) in [
            ("?media_kind=track", StatusCode::BAD_REQUEST),
            ("/track/1", StatusCode::BAD_REQUEST),
            ("/movie/9999", StatusCode::NOT_FOUND),
        ] {
            let path = format!("/content-marks/review{path}");
            assert_eq!(call(&app, "GET", &path, Value::Null).await.0, want);
        }
    }

    #[tokio::test]
    async fn a_film_replaced_by_another_cut_reads_as_not_checked() {
        let state = test_state().await;
        let pool = state.db.pool.clone();
        let movie_id = seed_movie(&state, "/lib/cut.mp4").await;
        let app = crate::build_router(state);
        call(&app, "PUT", "/content-marks", sample(movie_id)).await;
        let get = format!("/content-marks/movie/{movie_id}");
        for (secs, marks) in [(3600, 1), (3604, 1), (3900, 0), (3600, 1)] {
            sqlx::query("UPDATE media_files SET duration_secs = ?")
                .bind(secs)
                .execute(&pool)
                .await
                .unwrap();
            let (_, v) = call(&app, "GET", &get, Value::Null).await;
            assert_eq!(v["items"].as_array().unwrap().len(), marks, "{secs} s");
            assert_eq!(v["analysis"].is_null(), marks == 0, "{secs} s");
        }
    }

    #[tokio::test]
    async fn an_episode_is_listed_under_its_show() {
        let state = test_state().await;
        let file_id = seed_media_file(&state, "/lib/ep.mp4").await;
        let show: i64 = sqlx::query_scalar(
            "INSERT INTO shows (title, added_at) VALUES ('Test Show', '2026-01-01') RETURNING id",
        )
        .fetch_one(&state.db.pool)
        .await
        .unwrap();
        let episode: i64 = sqlx::query_scalar(
            "INSERT INTO episodes (show_id, season, episode, title, file_id) \
             VALUES (?, 1, 2, 'Two', ?) RETURNING id",
        )
        .bind(show)
        .bind(file_id)
        .fetch_one(&state.db.pool)
        .await
        .unwrap();
        let app = crate::build_router(state);
        let mut doc = put_doc(episode, &[]);
        doc["media_kind"] = json!("episode");
        call(&app, "PUT", "/content-marks", doc).await;
        let (_, v) = call(&app, "GET", "/content-marks/review", Value::Null).await;
        assert_eq!(v["films"][0]["title"], "Test Show S01E02 · Two");
        let path = format!("/content-marks/review/episode/{episode}");
        let (_, v) = call(&app, "GET", &path, Value::Null).await;
        assert_eq!(v["title"], "Test Show S01E02 · Two");
    }

    #[tokio::test]
    async fn marks_round_trip_and_manual_marks_survive_reanalysis() {
        let state = test_state().await;
        let movie_id = seed_movie(&state, "/lib/marks.mp4").await;
        let app = crate::build_router(state);
        let uri = format!("/api/media/content-marks/movie/{movie_id}");
        let get =
            || async { body_json(app.clone().oneshot(req("GET", &uri)).await.unwrap()).await };
        let send = |method: &'static str, path: &'static str, body: Value| {
            app.clone().oneshot(json_req(
                method,
                format!("/api/media{path}"),
                body.to_string(),
            ))
        };

        // Never analyzed: `analysis` is null, which is not "nothing to skip".
        let v = get().await;
        assert_eq!(v, json!({ "analysis": null, "items": [] }));

        let put = send("PUT", "/content-marks", sample(movie_id))
            .await
            .unwrap();
        assert_eq!(put.status(), StatusCode::OK);
        assert_eq!(body_json(put).await, json!({ "ok": true, "replaced": 2 }));

        // Swearing applies by itself; the violent scene waits for an admin.
        let v = get().await;
        assert_eq!(v["analysis"]["checked"], json!(["language"]));
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["category"], "language");
        approve_all(&app, movie_id).await;

        let v = get().await;
        assert_eq!(v["analysis"]["analyzer_version"], "0.1.0");
        assert_eq!(v["analysis"]["duration_ms"], 3_600_000);
        assert_eq!(v["analysis"]["analysis_secs"], 812.4);
        assert_eq!(
            v["analysis"]["checked"],
            json!(["violence", "sex", "language", "flashing"])
        );
        assert!(v["analysis"]["analyzed_at"].is_string());
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        // Ordered by start_ms, not by the order the analyzer sent them.
        assert_eq!(items[0]["category"], "violence");
        assert_eq!(items[0]["start_ms"], 61_200);
        assert_eq!(items[0]["end_ms"], 75_840);
        assert_eq!(items[0]["level"], 3);
        assert_eq!(items[0]["action"], "skip");
        assert_eq!(items[0]["source"], "detected");
        assert_eq!(items[0]["confidence"], 0.91);
        assert!(items[0]["id"].is_i64());
        assert_eq!(items[1]["category"], "language");
        assert_eq!(items[1]["action"], "mute");
        // Exactly the contract's item keys: detector and note stay server-side.
        let mut keys: Vec<&str> = items[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "action",
                "category",
                "confidence",
                "end_ms",
                "id",
                "level",
                "source",
                "start_ms"
            ]
        );

        let manual = send(
            "POST",
            "/content-marks/manual",
            json!({ "media_kind": "movie", "media_id": movie_id, "category": "sex", "level": 2,
                    "start_ms": 1000, "end_ms": 9000, "action": "skip" }),
        )
        .await
        .unwrap();
        assert_eq!(manual.status(), StatusCode::OK);
        let manual = body_json(manual).await;
        assert_eq!(manual["ok"], true);
        let manual_id = manual["id"].as_i64().unwrap();

        // A re-analysis replaces the detected marks nobody decided on and keeps
        // the manual one and the approved one.
        let mut again = sample(movie_id);
        again["analyzer_version"] = json!("0.2.0");
        again["marks"] = json!([{ "category": "flashing", "level": 3, "start_ms": 500_000,
                                   "end_ms": 503_000, "action": "skip" }]);
        let put = send("PUT", "/content-marks", again).await.unwrap();
        assert_eq!(body_json(put).await, json!({ "ok": true, "replaced": 1 }));
        let v = get().await;
        assert_eq!(v["analysis"]["analyzer_version"], "0.2.0");
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], manual_id);
        assert_eq!(items[0]["source"], "manual");
        assert_eq!(items[0]["confidence"], Value::Null);
        assert_eq!(items[1]["category"], "violence");
        assert_eq!(items[1]["source"], "detected");

        // An analysis that finds nothing still records that the film was checked.
        let mut clean = sample(movie_id);
        clean["marks"] = json!([]);
        let put = send("PUT", "/content-marks", clean).await.unwrap();
        assert_eq!(body_json(put).await, json!({ "ok": true, "replaced": 0 }));
        let v = get().await;
        assert!(v["analysis"].is_object());
        assert_eq!(v["items"].as_array().unwrap().len(), 2);

        let del = |id: i64| {
            app.clone()
                .oneshot(req("DELETE", format!("/api/media/content-marks/{id}")))
        };
        assert_eq!(del(manual_id).await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            del(manual_id).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(get().await["items"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn bad_marks_are_rejected_and_change_nothing() {
        let state = test_state().await;
        let movie_id = seed_movie(&state, "/lib/bad.mp4").await;
        let app = crate::build_router(state);
        let put = |body: Value| {
            app.clone().oneshot(json_req(
                "PUT",
                "/api/media/content-marks",
                body.to_string(),
            ))
        };
        assert_eq!(
            put(sample(movie_id)).await.unwrap().status(),
            StatusCode::OK
        );

        // One bad mark fails the whole document; the stored marks stay.
        let mut bad = sample(movie_id);
        bad["marks"][1]["end_ms"] = json!(10);
        assert_eq!(put(bad).await.unwrap().status(), StatusCode::BAD_REQUEST);
        let mut bad = sample(movie_id);
        bad["marks"][1]["action"] = json!("mute");
        assert_eq!(put(bad).await.unwrap().status(), StatusCode::BAD_REQUEST);
        let mut bad = sample(movie_id);
        bad["media_kind"] = json!("track");
        assert_eq!(put(bad).await.unwrap().status(), StatusCode::BAD_REQUEST);
        // A wrong type or a missing field never reaches the database.
        let mut bad = sample(movie_id);
        bad["marks"][0]["level"] = json!("strong");
        assert!(put(bad).await.unwrap().status().is_client_error());
        let mut bad = sample(movie_id);
        bad.as_object_mut().unwrap().remove("duration_ms");
        assert!(put(bad).await.unwrap().status().is_client_error());
        // Unknown title.
        assert_eq!(
            put(sample(9999)).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

        let manual = |body: Value| {
            app.clone().oneshot(json_req(
                "POST",
                "/api/media/content-marks/manual",
                body.to_string(),
            ))
        };
        let m = |id: i64, category: &str, action: &str| {
            json!({ "media_kind": "movie", "media_id": id, "category": category, "level": 1,
                    "start_ms": 0, "end_ms": 500, "action": action })
        };
        assert_eq!(
            manual(m(movie_id, "violence", "mute"))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            manual(m(9999, "violence", "skip")).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

        let get = app
            .clone()
            .oneshot(req(
                "GET",
                format!("/api/media/content-marks/review/movie/{movie_id}"),
            ))
            .await
            .unwrap();
        assert_eq!(body_json(get).await["items"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn writes_need_an_admin_and_reports_carry_the_callers_sub() {
        const SECRET: &str = "content-marks-test-secret";
        let state = test_state_enforce(SECRET).await;
        let movie_id = seed_movie(&state, "/lib/gated.mp4").await;
        let other_id = seed_movie(&state, "/lib/other.mp4").await;
        let app = crate::build_router(state);
        let admin = signed_principal(SECRET, "admin");
        let ann = signed_principal_for(SECRET, "user", "plex:ann");
        let bob = signed_principal_for(SECRET, "user", "plex:bob");

        let send = |method: &'static str, path: String, token: &str, body: Option<Value>| {
            let mut b = HttpRequest::builder()
                .method(method)
                .uri(format!("/api/media{path}"))
                .header("authorization", format!("Bearer {token}"));
            let body = match body {
                Some(v) => {
                    b = b.header("content-type", "application/json");
                    Body::from(v.to_string())
                }
                None => Body::empty(),
            };
            app.clone().oneshot(b.body(body).unwrap())
        };
        let marks_uri = format!("/content-marks/movie/{movie_id}");

        // Every admin route refuses a member with a 403 (a 401 would reach the
        // browser as the gateway's 502 for a broken principal).
        let manual = json!({ "media_kind": "movie", "media_id": movie_id, "category": "sex",
                             "level": 1, "start_ms": 0, "end_ms": 9, "action": "skip" });
        let sign_off = json!({ "media_kind": "movie", "media_id": movie_id,
                               "categories": ["violence"] });
        let one = format!("?media_kind=movie&media_id={movie_id}");
        for (method, path, body) in [
            ("PUT", "/content-marks".to_string(), Some(sample(movie_id))),
            ("POST", "/content-marks/manual".into(), Some(manual)),
            ("DELETE", "/content-marks/1".into(), None),
            (
                "PUT",
                "/content-marks/1".into(),
                Some(json!({ "status": "approved" })),
            ),
            ("POST", "/content-marks/reviewed".into(), Some(sign_off)),
            ("GET", "/content-marks/review".into(), None),
            (
                "GET",
                format!("/content-marks/review/movie/{movie_id}"),
                None,
            ),
            ("GET", "/content-reports".into(), None),
            ("GET", format!("/content-reports{one}"), None),
        ] {
            let res = send(method, path.clone(), &ann, body).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{method} {path}");
        }

        let put = send(
            "PUT",
            "/content-marks".into(),
            &admin,
            Some(sample(movie_id)),
        );
        assert_eq!(put.await.unwrap().status(), StatusCode::OK);
        // A member reads the marks: the automatic one, never the suggestion nor
        // that one was found.
        let got = send("GET", marks_uri.clone(), &ann, None).await.unwrap();
        assert_eq!(got.status(), StatusCode::OK);
        let v = body_json(got).await;
        assert_eq!(v["items"].as_array().unwrap().len(), 1);
        assert_eq!(v["items"][0]["category"], "language");
        assert_eq!(v["analysis"]["checked"], json!(["language"]));
        assert!(!v.to_string().contains("suggested"));

        let report = |token: &str, id: i64, kind: &str, category: Option<&str>| {
            let mut body = json!({ "media_kind": "movie", "media_id": id, "kind": kind,
                                   "position_ms": 123_000 });
            if let Some(c) = category {
                body["category"] = json!(c);
            }
            // A `sub` in the query never overrides the verified principal.
            send(
                "POST",
                "/content-reports?sub=plex:victim".into(),
                token,
                Some(body),
            )
        };
        for (token, id, kind, category) in [
            (&ann, movie_id, "missed", Some("violence")),
            (&bob, movie_id, "missed", None),
            (&bob, movie_id, "wrong_cut", Some("language")),
            (&ann, other_id, "wrong_cut", None),
        ] {
            let r = report(token, id, kind, category).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            assert_eq!(body_json(r).await, json!({ "ok": true }));
        }
        assert_eq!(
            report(&ann, movie_id, "boring", None)
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            report(&ann, 9999, "missed", None).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

        let one = send(
            "GET",
            format!("/content-reports?media_kind=movie&media_id={movie_id}"),
            &admin,
            None,
        );
        let v = body_json(one.await.unwrap()).await;
        assert_eq!(v["missed"], 2);
        assert_eq!(v["wrong_cut"], 1);
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        // Newest first, each under the sub that filed it.
        assert_eq!(items[0]["sub"], "plex:bob");
        assert_eq!(items[0]["kind"], "wrong_cut");
        assert_eq!(items[0]["category"], "language");
        assert_eq!(items[0]["position_ms"], 123_000);
        assert_eq!(items[2]["sub"], "plex:ann");
        assert!(items.iter().all(|i| i["sub"] != "plex:victim"));

        let all = send("GET", "/content-reports".into(), &admin, None);
        let v = body_json(all.await.unwrap()).await;
        assert_eq!(
            v,
            json!({ "films": [
                { "media_kind": "movie", "media_id": movie_id, "missed": 2, "wrong_cut": 1 },
                { "media_kind": "movie", "media_id": other_id, "missed": 0, "wrong_cut": 1 },
            ] })
        );
        // A title nobody reported: zeros, not an error.
        let none = send(
            "GET",
            "/content-reports?media_kind=episode&media_id=5".into(),
            &admin,
            None,
        );
        assert_eq!(
            body_json(none.await.unwrap()).await,
            json!({ "missed": 0, "wrong_cut": 0, "items": [] })
        );
        let bad = send("GET", "/content-reports?media_id=5".into(), &admin, None);
        assert_eq!(bad.await.unwrap().status(), StatusCode::BAD_REQUEST);

        // Account deletion (`DELETE /watch`) takes the member's reports with it.
        let gone = send("DELETE", "/watch".into(), &ann, None).await.unwrap();
        assert_eq!(gone.status(), StatusCode::OK);
        let all = send("GET", "/content-reports".into(), &admin, None);
        let v = body_json(all.await.unwrap()).await;
        assert_eq!(
            v,
            json!({ "films": [
                { "media_kind": "movie", "media_id": movie_id, "missed": 1, "wrong_cut": 1 },
            ] })
        );
    }
}
