//! Markers (intro / credits / recap — M6 "Skip Intro"), and how far the
//! detector (`marker_pass`) has got in finding them.

use super::catalog::media_exists;
use super::*;

#[derive(Debug, Deserialize)]
pub struct MarkerQuery {
    pub media_kind: String,
    pub media_id: i64,
    /// Required for DELETE (which marker to remove); ignored by GET (returns all).
    pub marker_type: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MarkerUpsert {
    pub media_kind: String,
    pub media_id: i64,
    pub marker_type: String,
    pub start_secs: i64,
    pub end_secs: i64,
    /// The same edges to the millisecond; both or neither. Without them the
    /// whole seconds are the edges.
    #[serde(default)]
    pub start_ms: Option<i64>,
    #[serde(default)]
    pub end_ms: Option<i64>,
    #[serde(default)]
    pub source: Option<String>,
}

impl MarkerUpsert {
    /// The edges in ms: as given, else the whole seconds.
    fn edges_ms(&self) -> (i64, i64) {
        match (self.start_ms, self.end_ms) {
            (Some(start), Some(end)) => (start, end),
            _ => (self.start_secs * 1000, self.end_secs * 1000),
        }
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct MarkerRow {
    marker_type: String,
    start_secs: i64,
    end_secs: i64,
    start_ms: i64,
    end_ms: i64,
    source: String,
    updated_at: String,
}

/// Pure validation of a marker upsert. Returns an error message, or `None`.
pub(super) fn validate_marker(m: &MarkerUpsert) -> Option<&'static str> {
    if !matches!(m.marker_type.as_str(), "intro" | "credits" | "recap") {
        return Some("marker_type must be 'intro', 'credits' or 'recap'");
    }
    if m.start_secs < 0 || m.end_secs <= m.start_secs {
        return Some("require 0 <= start_secs < end_secs");
    }
    match (m.start_ms, m.end_ms) {
        (None, None) => {}
        (Some(start), Some(end)) => {
            if start < 0 || end <= start {
                return Some("require 0 <= start_ms < end_ms");
            }
            // Older clients read the seconds: the two must say the same.
            if (start - m.start_secs * 1000).abs() >= 1000
                || (end - m.end_secs * 1000).abs() >= 1000
            {
                return Some("start_ms / end_ms must be within a second of start_secs / end_secs");
            }
        }
        _ => return Some("give both start_ms and end_ms, or neither"),
    }
    if let Some(s) = &m.source
        && !matches!(s.as_str(), "manual" | "imported" | "detected")
    {
        return Some("source must be 'manual', 'imported', or 'detected'");
    }
    None
}

/// GET markers for one title. Readable by any member — the client needs them to
/// render Skip Intro / Skip Credits. Markers are title-scoped, not per-user.
pub(super) async fn get_markers(
    State(state): State<AppState>,
    Query(q): Query<MarkerQuery>,
) -> AppResult<Json<Value>> {
    let rows = sqlx::query_as::<_, MarkerRow>(
        "SELECT marker_type, start_secs, end_secs, \
         COALESCE(start_ms, start_secs * 1000) AS start_ms, \
         COALESCE(end_ms, end_secs * 1000) AS end_ms, source, updated_at \
         FROM media_markers WHERE media_kind = ? AND media_id = ? ORDER BY marker_type",
    )
    .bind(&q.media_kind)
    .bind(q.media_id)
    .fetch_all(&state.db.pool)
    .await?;

    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "marker_type": r.marker_type,
                "start_secs": r.start_secs,
                "end_secs": r.end_secs,
                "start_ms": r.start_ms,
                "end_ms": r.end_ms,
                "source": r.source,
                "updated_at": r.updated_at,
            })
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

/// PUT (upsert) an intro/credits/recap marker. Admin-only; the title must exist.
pub(super) async fn put_marker(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Json(body): Json<MarkerUpsert>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;

    if let Some(msg) = validate_marker(&body) {
        return Err(AppError::BadRequest(msg.into()));
    }
    match media_exists(&state, &body.media_kind, body.media_id).await? {
        None => return Err(AppError::BadRequest("unknown media_kind".into())),
        Some(false) => return Err(AppError::NotFound),
        Some(true) => {}
    }

    let source = body.source.as_deref().unwrap_or("manual");
    let updated_at = chrono::Utc::now().to_rfc3339();
    let (start_ms, end_ms) = body.edges_ms();
    sqlx::query(
        "INSERT INTO media_markers \
         (media_kind, media_id, marker_type, start_secs, end_secs, source, updated_at, \
          start_ms, end_ms) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(media_kind, media_id, marker_type) DO UPDATE SET \
         start_secs = excluded.start_secs, end_secs = excluded.end_secs, \
         start_ms = excluded.start_ms, end_ms = excluded.end_ms, \
         source = excluded.source, updated_at = excluded.updated_at",
    )
    .bind(&body.media_kind)
    .bind(body.media_id)
    .bind(&body.marker_type)
    .bind(body.start_secs)
    .bind(body.end_secs)
    .bind(source)
    .bind(&updated_at)
    .bind(start_ms)
    .bind(end_ms)
    .execute(&state.db.pool)
    .await?;

    Ok(Json(json!({ "ok": true, "updated_at": updated_at })))
}

/// DELETE one marker (by media_kind+media_id+marker_type). Admin-only.
pub(super) async fn delete_marker(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<MarkerQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;

    let marker_type = q
        .marker_type
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("marker_type required".into()))?;

    let res = sqlx::query(
        "DELETE FROM media_markers WHERE media_kind = ? AND media_id = ? AND marker_type = ?",
    )
    .bind(&q.media_kind)
    .bind(q.media_id)
    .bind(&marker_type)
    .execute(&state.db.pool)
    .await?;

    Ok(Json(json!({ "ok": true, "deleted": res.rows_affected() })))
}

/// `GET /api/media/markers/coverage`: how many episodes have each marker and
/// from which source, how far the detector has got through the library, and
/// why it stayed quiet where it did. Admin only, like the duplicate gate's
/// report.
pub(super) async fn marker_coverage(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;
    let rule = crate::marker_detect::FINGERPRINT_RULE;

    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episodes")
        .fetch_one(&state.db.pool)
        .await?;
    let by_source: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT m.marker_type, m.source, COUNT(*) \
         FROM media_markers m JOIN episodes e ON e.id = m.media_id \
         WHERE m.media_kind = 'episode' GROUP BY m.marker_type, m.source",
    )
    .fetch_all(&state.db.pool)
    .await?;
    let (episode_files, fingerprinted, unusable, stored_bytes): (i64, i64, i64, i64) =
        sqlx::query_as(
            "SELECT COUNT(*), \
             COALESCE(SUM(current AND error IS NULL), 0), \
             COALESCE(SUM(current AND error IS NOT NULL), 0), \
             COALESCE(SUM(bytes), 0) \
             FROM (SELECT mf.id, fp.error, \
                   COALESCE(fp.rule = ?1 AND fp.size_bytes = mf.size_bytes \
                            AND fp.mtime = mf.mtime, 0) AS current, \
                   COALESCE(LENGTH(fp.head_fp), 0) + COALESCE(LENGTH(fp.tail_fp), 0) \
                   + COALESCE(LENGTH(fp.body_fp), 0) + COALESCE(LENGTH(fp.head_silence), 0) \
                   + COALESCE(LENGTH(fp.tail_silence), 0) AS bytes \
                   FROM media_files mf LEFT JOIN marker_fingerprints fp ON fp.file_id = mf.id \
                   WHERE mf.id IN (SELECT file_id FROM episodes))",
        )
        .bind(rule)
        .fetch_one(&state.db.pool)
        .await?;
    let verdicts: Vec<(String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT marker_type, outcome, reason, COUNT(*) FROM marker_detections \
         WHERE rule = ? GROUP BY marker_type, outcome, reason",
    )
    .bind(rule)
    .fetch_all(&state.db.pool)
    .await?;

    let mut episodes = json!({ "total": total });
    let mut sources = json!({});
    let mut detector = json!({});
    for kind in ["intro", "credits", "recap"] {
        let mut with = 0;
        let mut per_source = json!({ "manual": 0, "imported": 0, "detected": 0 });
        for (_, source, count) in by_source.iter().filter(|r| r.0 == kind) {
            with += count;
            per_source[source.as_str()] = json!(count);
        }
        episodes[format!("with_{kind}")] = json!(with);
        sources[kind] = per_source;
        // Files, not episodes: what the detector concluded for each file.
        let (mut found, mut kept, mut quiet) = (0, json!({}), json!({}));
        for (_, outcome, reason, count) in verdicts.iter().filter(|r| r.0 == kind) {
            match (outcome.as_str(), reason) {
                ("detected", None) => found += count,
                ("detected", Some(reason)) => {
                    found += count;
                    kept[reason.as_str()] = json!(count);
                }
                (_, reason) => quiet[reason.as_deref().unwrap_or("unknown")] = json!(count),
            }
        }
        detector[kind] = json!({ "detected": found, "not_written": kept, "quiet": quiet });
    }
    let judged: i64 =
        sqlx::query_scalar("SELECT COUNT(DISTINCT file_id) FROM marker_detections WHERE rule = ?")
            .bind(rule)
            .fetch_one(&state.db.pool)
            .await?;

    Ok(Json(json!({
        "rule": rule,
        "episodes": episodes,
        "by_source": sources,
        "files": {
            "episode_files": episode_files,
            "fingerprinted": fingerprinted,
            "unusable": unusable,
            "pending": episode_files - fingerprinted - unusable,
            "judged": judged,
            "fingerprint_bytes": stored_bytes,
        },
        "detector": detector,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;

    use tower::ServiceExt;

    #[test]
    fn validate_marker_rules() {
        let mk = |mt: &str, start: i64, end: i64, source: Option<&str>| MarkerUpsert {
            media_kind: "movie".into(),
            media_id: 1,
            marker_type: mt.into(),
            start_secs: start,
            end_secs: end,
            start_ms: None,
            end_ms: None,
            source: source.map(|s| s.to_string()),
        };
        assert!(validate_marker(&mk("intro", 0, 90, None)).is_none());
        assert!(validate_marker(&mk("credits", 3000, 3300, Some("detected"))).is_none());
        assert!(validate_marker(&mk("bogus", 0, 90, None)).is_some());
        assert!(validate_marker(&mk("intro", 90, 90, None)).is_some()); // end <= start
        assert!(validate_marker(&mk("intro", -1, 90, None)).is_some()); // start < 0
        assert!(validate_marker(&mk("intro", 0, 90, Some("weird"))).is_some());
        assert!(validate_marker(&mk("recap", 0, 45, Some("detected"))).is_none());
        // Millisecond edges: both or neither, ordered, and agreeing with the
        // seconds older clients read.
        let ms = |start_ms: Option<i64>, end_ms: Option<i64>| MarkerUpsert {
            start_ms,
            end_ms,
            ..mk("intro", 12, 90, None)
        };
        assert!(validate_marker(&ms(Some(12_400), Some(89_700))).is_none());
        assert_eq!(ms(Some(12_400), Some(89_700)).edges_ms(), (12_400, 89_700));
        assert_eq!(ms(None, None).edges_ms(), (12_000, 90_000));
        assert!(validate_marker(&ms(Some(12_400), None)).is_some());
        assert!(validate_marker(&ms(Some(89_700), Some(12_400))).is_some());
        assert!(validate_marker(&ms(Some(-5), Some(89_700))).is_some());
        assert!(validate_marker(&ms(Some(14_000), Some(89_700))).is_some());
    }

    #[tokio::test]
    async fn markers_carry_millisecond_edges_and_a_recap() {
        let state = test_state().await;
        let file_id = seed_media_file(&state, "/lib/marker-ms.mp4").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;
        // A row written before the millisecond columns existed.
        sqlx::query(
            "INSERT INTO media_markers (media_kind, media_id, marker_type, start_secs, \
             end_secs, source, updated_at) VALUES ('movie', ?, 'credits', 3000, 3300, 'imported', 't')",
        )
        .bind(movie_id)
        .execute(&state.db.pool)
        .await
        .unwrap();
        let app = crate::build_router(state);
        let put = |body: Value| {
            app.clone()
                .oneshot(json_req("PUT", "/api/media/markers", body.to_string()))
        };
        let base = json!({ "media_kind": "movie", "media_id": movie_id });
        let with = |extra: Value| {
            let mut body = base.clone();
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            body
        };
        let ok = put(with(json!({
            "marker_type": "intro", "start_secs": 12, "end_secs": 90,
            "start_ms": 12_400, "end_ms": 89_700, "source": "detected"
        })))
        .await
        .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let recap = put(with(json!({
            "marker_type": "recap", "start_secs": 0, "end_secs": 12
        })))
        .await
        .unwrap();
        assert_eq!(recap.status(), StatusCode::OK);
        let bad = put(with(json!({
            "marker_type": "intro", "start_secs": 12, "end_secs": 90, "start_ms": 12_400
        })))
        .await
        .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let unknown = put(with(json!({
            "marker_type": "outro", "start_secs": 12, "end_secs": 90
        })))
        .await
        .unwrap();
        assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);

        let get = app
            .oneshot(req(
                "GET",
                format!("/api/media/markers?media_kind=movie&media_id={movie_id}"),
            ))
            .await
            .unwrap();
        let v = body_json(get).await;
        let items = v["items"].as_array().unwrap();
        let brief: Vec<Value> = items
            .iter()
            .map(|i| {
                json!([
                    i["marker_type"],
                    i["start_secs"],
                    i["end_secs"],
                    i["start_ms"],
                    i["end_ms"],
                    i["source"]
                ])
            })
            .collect();
        assert_eq!(
            json!(brief),
            json!([
                ["credits", 3000, 3300, 3_000_000, 3_300_000, "imported"],
                ["intro", 12, 90, 12_400, 89_700, "detected"],
                ["recap", 0, 12, 0, 12_000, "manual"],
            ])
        );
        let mut keys: Vec<&str> = items[1]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "end_ms",
                "end_secs",
                "marker_type",
                "source",
                "start_ms",
                "start_secs",
                "updated_at"
            ]
        );
    }

    #[tokio::test]
    async fn coverage_counts_markers_by_source_and_the_detectors_reasons_for_an_admin_only() {
        let secret = "marker-secret";
        let state = test_state_enforce(secret).await;
        let pool = &state.db.pool;
        let show: i64 = sqlx::query("INSERT INTO shows (title, added_at) VALUES ('Show', 't')")
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
        let mut episodes = Vec::new();
        for n in 1..=4 {
            let file = seed_media_file(&state, &format!("/media/tv/Show/S01E0{n}.mkv")).await;
            let episode: i64 = sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, file_id) VALUES (?, 1, ?, ?)",
            )
            .bind(show)
            .bind(n)
            .bind(file)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
            episodes.push((episode, file));
        }
        // Files 1-3 are fingerprinted (3 as a failure), 4 is pending.
        for (i, (_, file)) in episodes.iter().take(3).enumerate() {
            sqlx::query(
                "INSERT INTO marker_fingerprints (file_id, rule, size_bytes, mtime, head_fp, \
                 tail_fp, error, computed_at) \
                 SELECT id, ?, size_bytes, mtime, ?, ?, ?, 't' FROM media_files WHERE id = ?",
            )
            .bind(crate::marker_detect::FINGERPRINT_RULE)
            .bind((i < 2).then(|| vec![0u8; 100]))
            .bind((i < 2).then(|| vec![0u8; 50]))
            .bind((i == 2).then_some("too short"))
            .bind(file)
            .execute(pool)
            .await
            .unwrap();
        }
        let marker = |episode: i64, kind: &'static str, source: &'static str| {
            sqlx::query(
                "INSERT INTO media_markers (media_kind, media_id, marker_type, start_secs, \
                 end_secs, source, updated_at) VALUES ('episode', ?, ?, 1, 30, ?, 't')",
            )
            .bind(episode)
            .bind(kind)
            .bind(source)
            .execute(pool)
        };
        marker(episodes[0].0, "intro", "detected").await.unwrap();
        marker(episodes[1].0, "intro", "manual").await.unwrap();
        marker(episodes[0].0, "credits", "detected").await.unwrap();
        let verdict = |file: i64,
                       kind: &'static str,
                       outcome: &'static str,
                       reason: Option<&'static str>| {
            sqlx::query(
                "INSERT INTO marker_detections (file_id, marker_type, rule, outcome, reason, judged_at) \
                 VALUES (?, ?, ?, ?, ?, 't')",
            )
            .bind(file)
            .bind(kind)
            .bind(crate::marker_detect::FINGERPRINT_RULE)
            .bind(outcome)
            .bind(reason)
            .execute(pool)
        };
        verdict(episodes[0].1, "intro", "detected", None)
            .await
            .unwrap();
        verdict(episodes[1].1, "intro", "detected", Some("kept_manual"))
            .await
            .unwrap();
        verdict(episodes[0].1, "credits", "detected", None)
            .await
            .unwrap();
        verdict(episodes[1].1, "credits", "quiet", Some("no_shared_audio"))
            .await
            .unwrap();
        verdict(episodes[0].1, "recap", "quiet", Some("no_previous_episode"))
            .await
            .unwrap();
        verdict(episodes[1].1, "recap", "quiet", Some("no_replayed_audio"))
            .await
            .unwrap();
        let app = crate::build_router(state);

        let user = app
            .clone()
            .oneshot(bearer_req(
                "GET",
                "/api/media/markers/coverage",
                &signed_principal(secret, "user"),
            ))
            .await
            .unwrap();
        assert_eq!(user.status(), StatusCode::UNAUTHORIZED);
        let admin = app
            .oneshot(bearer_req(
                "GET",
                "/api/media/markers/coverage",
                &signed_principal(secret, "admin"),
            ))
            .await
            .unwrap();
        assert_eq!(admin.status(), StatusCode::OK);
        let body = body_json(admin).await;
        assert_eq!(
            body["episodes"],
            json!({ "total": 4, "with_intro": 2, "with_credits": 1, "with_recap": 0 })
        );
        assert_eq!(
            body["by_source"]["intro"],
            json!({ "manual": 1, "imported": 0, "detected": 1 })
        );
        assert_eq!(
            body["files"],
            json!({
                "episode_files": 4, "fingerprinted": 2, "unusable": 1, "pending": 1,
                "judged": 2, "fingerprint_bytes": 300
            })
        );
        assert_eq!(
            body["detector"]["intro"],
            json!({ "detected": 2, "not_written": { "kept_manual": 1 }, "quiet": {} })
        );
        assert_eq!(
            body["detector"]["credits"]["quiet"],
            json!({ "no_shared_audio": 1 })
        );
        assert_eq!(
            body["detector"]["recap"]["quiet"],
            json!({ "no_previous_episode": 1, "no_replayed_audio": 1 })
        );
    }

    #[tokio::test]
    async fn markers_round_trip() {
        // §M6: title-scoped intro/credits markers. test_state is Off mode, so the
        // admin gate allows and we exercise the upsert/get/delete path end-to-end.
        let state = test_state().await;
        let file_id = seed_media_file(&state, "/lib/marker.mp4").await;
        let movie_id = seed_movie_for_file(&state, file_id).await;
        let app = crate::build_router(state);

        let put = |kind: &str, start: i64, end: i64| {
            app.clone().oneshot(json_req(
                "PUT",
                "/api/media/markers",
                json!({
                    "media_kind": "movie",
                    "media_id": movie_id,
                    "marker_type": kind,
                    "start_secs": start,
                    "end_secs": end
                })
                .to_string(),
            ))
        };

        assert_eq!(put("intro", 0, 90).await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            put("credits", 3000, 3300).await.unwrap().status(),
            StatusCode::OK
        );

        let get = app
            .clone()
            .oneshot(req(
                "GET",
                format!("/api/media/markers?media_kind=movie&media_id={movie_id}"),
            ))
            .await
            .unwrap();
        assert_eq!(get.status(), StatusCode::OK);
        let v = body_json(get).await;
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        // credits sorts before intro alphabetically.
        assert_eq!(items[0]["marker_type"], "credits");
        assert_eq!(items[1]["marker_type"], "intro");
        assert_eq!(items[1]["start_secs"], 0);
        assert_eq!(items[1]["end_secs"], 90);

        // Upsert overwrites the existing intro span.
        assert_eq!(put("intro", 5, 100).await.unwrap().status(), StatusCode::OK);

        // Unknown media_id → 404.
        let put404 = app
            .clone()
            .oneshot(json_req(
                "PUT",
                "/api/media/markers",
                json!({
                    "media_kind": "movie",
                    "media_id": 9999,
                    "marker_type": "intro",
                    "start_secs": 0,
                    "end_secs": 90
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(put404.status(), StatusCode::NOT_FOUND);

        // Delete the intro marker.
        let del = app
            .clone()
            .oneshot(req(
                "DELETE",
                format!(
                    "/api/media/markers?media_kind=movie&media_id={movie_id}&marker_type=intro"
                ),
            ))
            .await
            .unwrap();
        assert_eq!(del.status(), StatusCode::OK);

        let get2 = app
            .oneshot(req(
                "GET",
                format!("/api/media/markers?media_kind=movie&media_id={movie_id}"),
            ))
            .await
            .unwrap();
        let v2 = body_json(get2).await;
        assert_eq!(v2["items"].as_array().unwrap().len(), 1); // only credits remains
    }
}
