//! Content marks (family filters): spans of a title a viewer may want skipped
//! or muted, the per-title analysis record, and viewers' reports about them.
//!
//! Skip or mute only: nothing here touches the film file or writes an altered
//! copy. Marks are title-scoped and shared; what a person does with them is
//! their gateway policy (`filters`). A help, not a guarantee.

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
const MAX_NOTE_CHARS: usize = 500;
const MAX_LABEL_CHARS: usize = 64;

const CATEGORIES: &[&str] = &["violence", "sex", "language", "flashing"];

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

#[derive(Debug, Deserialize)]
pub struct MarksQuery {
    pub media_kind: String,
    pub media_id: i64,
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
    checked: String,
}

/// GET the marks of one title, ordered by start. Readable by any member: the
/// player builds its cut plan from them. `analysis: null` means the title has
/// not been checked, which is not the same as "nothing to skip".
pub(super) async fn get_content_marks(
    State(state): State<AppState>,
    Query(q): Query<MarksQuery>,
) -> AppResult<Json<Value>> {
    let analysis = sqlx::query_as::<_, AnalysisRow>(
        "SELECT analyzer_version, analyzed_at, duration_ms, analysis_secs, checked \
         FROM content_analysis WHERE media_kind = ? AND media_id = ?",
    )
    .bind(&q.media_kind)
    .bind(q.media_id)
    .fetch_optional(&state.db.pool)
    .await?;
    let rows = sqlx::query_as::<_, MarkRow>(
        "SELECT id, category, level, start_ms, end_ms, action, source, confidence \
         FROM content_marks WHERE media_kind = ? AND media_id = ? \
         ORDER BY start_ms, end_ms, id",
    )
    .bind(&q.media_kind)
    .bind(q.media_id)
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
        json!({
            "analyzer_version": a.analyzer_version,
            "analyzed_at": a.analyzed_at,
            "duration_ms": a.duration_ms,
            "analysis_secs": a.analysis_secs,
            "checked": a.checked.split(',').filter(|c| !c.is_empty()).collect::<Vec<_>>(),
        })
    });
    Ok(Json(json!({ "analysis": analysis, "items": items })))
}

/// PUT the analyzer's marks document. Admin-only. Replaces every detected
/// mark of the title and upserts its analysis row in one transaction; manual
/// marks survive a re-analysis.
pub(super) async fn put_content_marks(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(body): Json<MarksDocument>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;

    if let Some(msg) = validate_document(&body) {
        return Err(AppError::BadRequest(msg.into()));
    }
    require_title(&state, &body.media_kind, body.media_id).await?;

    let now = chrono::Utc::now().to_rfc3339();
    let mut tx = state.db.pool.begin().await?;
    sqlx::query(
        "DELETE FROM content_marks \
         WHERE media_kind = ? AND media_id = ? AND source = 'detected'",
    )
    .bind(&body.media_kind)
    .bind(body.media_id)
    .execute(&mut *tx)
    .await?;
    for m in &body.marks {
        sqlx::query(
            "INSERT INTO content_marks \
             (media_kind, media_id, category, level, start_ms, end_ms, action, source, \
              confidence, detector, note, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, 'detected', ?, ?, ?, ?)",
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
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT INTO content_analysis \
         (media_kind, media_id, analyzer_version, analyzed_at, duration_ms, analysis_secs, checked) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(media_kind, media_id) DO UPDATE SET \
         analyzer_version = excluded.analyzer_version, analyzed_at = excluded.analyzed_at, \
         duration_ms = excluded.duration_ms, analysis_secs = excluded.analysis_secs, \
         checked = excluded.checked",
    )
    .bind(&body.media_kind)
    .bind(body.media_id)
    .bind(&body.analyzer_version)
    .bind(&now)
    .bind(body.duration_ms)
    .bind(body.analysis_secs)
    .bind(body.checked.join(","))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(Json(json!({ "ok": true, "replaced": body.marks.len() })))
}

/// POST one hand-placed mark. Admin-only; it outlives every re-analysis.
pub(super) async fn post_manual_mark(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(body): Json<ManualMark>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;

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
         (media_kind, media_id, category, level, start_ms, end_ms, action, source, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'manual', ?)",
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

/// DELETE one mark by id, detected or manual. Admin-only; 404 when it is gone.
pub(super) async fn delete_content_mark(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<i64>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;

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
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;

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
            duration_ms: 5_400_000,
            analysis_secs: Some(812.4),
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
            "duration_ms": 5_400_000, "analysis_secs": 812.4,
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

    #[tokio::test]
    async fn marks_round_trip_and_manual_marks_survive_reanalysis() {
        let state = test_state().await;
        let movie_id = seed_movie(&state, "/lib/marks.mp4").await;
        let app = crate::build_router(state);
        let uri = format!("/api/media/content-marks?media_kind=movie&media_id={movie_id}");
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

        let v = get().await;
        assert_eq!(v["analysis"]["analyzer_version"], "0.1.0");
        assert_eq!(v["analysis"]["duration_ms"], 5_400_000);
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

        // A re-analysis replaces the detected marks and keeps the manual one.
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
        assert_eq!(items[1]["category"], "flashing");
        assert_eq!(items[1]["source"], "detected");

        // An analysis that finds nothing still records that the film was checked.
        let mut clean = sample(movie_id);
        clean["marks"] = json!([]);
        let put = send("PUT", "/content-marks", clean).await.unwrap();
        assert_eq!(body_json(put).await, json!({ "ok": true, "replaced": 0 }));
        let v = get().await;
        assert!(v["analysis"].is_object());
        assert_eq!(v["items"].as_array().unwrap().len(), 1);

        let del = |id: i64| {
            app.clone()
                .oneshot(req("DELETE", format!("/api/media/content-marks/{id}")))
        };
        assert_eq!(del(manual_id).await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            del(manual_id).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(get().await["items"].as_array().unwrap().len(), 0);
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
                format!("/api/media/content-marks?media_kind=movie&media_id={movie_id}"),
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
        let marks_uri = format!("/content-marks?media_kind=movie&media_id={movie_id}");

        // A member may not write marks, place one, or delete one.
        let denied = [
            send("PUT", "/content-marks".into(), &ann, Some(sample(movie_id))),
            send(
                "POST",
                "/content-marks/manual".into(),
                &ann,
                Some(
                    json!({ "media_kind": "movie", "media_id": movie_id, "category": "sex",
                             "level": 1, "start_ms": 0, "end_ms": 9, "action": "skip" }),
                ),
            ),
            send("DELETE", "/content-marks/1".into(), &ann, None),
            send("GET", "/content-reports".into(), &ann, None),
        ];
        for d in denied {
            assert_eq!(d.await.unwrap().status(), StatusCode::UNAUTHORIZED);
        }

        let put = send(
            "PUT",
            "/content-marks".into(),
            &admin,
            Some(sample(movie_id)),
        );
        assert_eq!(put.await.unwrap().status(), StatusCode::OK);
        // Any member reads the marks.
        let got = send("GET", marks_uri, &ann, None).await.unwrap();
        assert_eq!(got.status(), StatusCode::OK);
        assert_eq!(body_json(got).await["items"].as_array().unwrap().len(), 2);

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
