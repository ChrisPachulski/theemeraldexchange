//! Duplicate-episode flags (`dup_gate`): the read side of the gate. Admin
//! only, because it lists library paths. Read-only: a flag is evidence for a
//! person, and resolving one (which slot holds the wrong file) happens in
//! Sonarr, never here. The episode text gate's flags (`scanner::text_gate`)
//! are listed beside them: the same kind of evidence, from what is said in a
//! file rather than how it sounds.

use super::*;

/// `(show_id, file_id, other_file_id, show title, ber_a, ber_b, offset_ms, detected_at)`.
type FlagRow = (i64, i64, i64, String, f64, f64, i64, String);

/// One side of a flagged pair.
async fn file_side(state: &AppState, show_id: i64, file_id: i64) -> AppResult<Value> {
    let (path, duration_secs): (String, Option<i64>) =
        sqlx::query_as("SELECT path, duration_secs FROM media_files WHERE id = ?")
            .bind(file_id)
            .fetch_one(&state.db.pool)
            .await?;
    let slots: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT season, episode, title FROM episodes \
         WHERE show_id = ? AND file_id = ? ORDER BY season, episode",
    )
    .bind(show_id)
    .bind(file_id)
    .fetch_all(&state.db.pool)
    .await?;
    Ok(json!({
        "file_id": file_id,
        "path": path,
        "duration_secs": duration_secs,
        "slots": slots
            .into_iter()
            .map(|(season, episode, title)| json!({
                "season": season,
                "episode": episode,
                "title": title,
            }))
            .collect::<Vec<_>>(),
    }))
}

/// `GET /api/media/duplicates`: every open flag with both files' slots, plus
/// how far the gate has got through the library.
pub(super) async fn list_duplicates(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;

    let (episode_files, fingerprinted, unusable): (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(DISTINCT e.file_id), \
         COUNT(DISTINCT CASE WHEN fp.fp_a IS NOT NULL AND fp.fp_b IS NOT NULL \
               AND fp.rule = ?1 AND fp.size_bytes = mf.size_bytes AND fp.mtime = mf.mtime \
               THEN fp.file_id END), \
         COUNT(DISTINCT CASE WHEN (fp.fp_a IS NULL OR fp.fp_b IS NULL) \
               AND fp.rule = ?1 AND fp.size_bytes = mf.size_bytes AND fp.mtime = mf.mtime \
               THEN fp.file_id END) \
         FROM episodes e JOIN media_files mf ON mf.id = e.file_id \
         LEFT JOIN media_fingerprints fp ON fp.file_id = e.file_id",
    )
    .bind(crate::dup_gate::FINGERPRINT_RULE)
    .fetch_one(&state.db.pool)
    .await?;

    let rows: Vec<FlagRow> = sqlx::query_as(
        "SELECT f.show_id, f.file_id, f.other_file_id, s.title, f.ber_a, f.ber_b, \
         f.offset_ms, f.detected_at \
         FROM episode_duplicate_flags f JOIN shows s ON s.id = f.show_id \
         WHERE f.rule = ? ORDER BY s.title, f.file_id, f.other_file_id",
    )
    .bind(crate::dup_gate::FINGERPRINT_RULE)
    .fetch_all(&state.db.pool)
    .await?;
    let mut flags = Vec::with_capacity(rows.len());
    for (show_id, file_id, other_file_id, show, ber_a, ber_b, offset_ms, detected_at) in rows {
        flags.push(json!({
            "show_id": show_id,
            "show": show,
            "ber": [ber_a, ber_b],
            "offset_ms": offset_ms,
            "detected_at": detected_at,
            "a": file_side(&state, show_id, file_id).await?,
            "b": file_side(&state, show_id, other_file_id).await?,
        }));
    }

    // (show_id, show, file_id, slot, text slot, score, runner-up, terms, source, detected_at)
    type TextFlagRow = (
        i64,
        String,
        i64,
        i64,
        i64,
        i64,
        i64,
        f64,
        f64,
        String,
        String,
        String,
    );
    let rows: Vec<TextFlagRow> = sqlx::query_as(
        "SELECT f.show_id, s.title, f.file_id, f.slot_season, f.slot_episode, \
         f.text_season, f.text_episode, f.score, f.runner_up, f.terms, f.source, f.detected_at \
         FROM episode_text_flags f JOIN shows s ON s.id = f.show_id \
         WHERE f.rule = ? ORDER BY s.title, f.slot_season, f.slot_episode, f.file_id",
    )
    .bind(crate::scanner::text_gate::TEXT_RULE)
    .fetch_all(&state.db.pool)
    .await?;
    let mut text_flags = Vec::with_capacity(rows.len());
    for (show_id, show, file_id, s, e, ts, te, score, runner_up, terms, source, detected_at) in rows
    {
        text_flags.push(json!({
            "show_id": show_id,
            "show": show,
            "slot": { "season": s, "episode": e },
            "text_matches": { "season": ts, "episode": te },
            "score": score,
            "runner_up": runner_up,
            "terms": serde_json::from_str::<Value>(&terms).unwrap_or(Value::Null),
            "source": source,
            "detected_at": detected_at,
            "file": file_side(&state, show_id, file_id).await?,
        }));
    }

    Ok(Json(json!({
        "text_flags": text_flags,
        "rule": crate::dup_gate::FINGERPRINT_RULE,
        "coverage": {
            "episode_files": episode_files,
            "fingerprinted": fingerprinted,
            "unusable": unusable,
            "pending": episode_files - fingerprinted - unusable,
        },
        "flags": flags,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;

    async fn seed_flagged_pair(state: &AppState) -> (i64, i64) {
        let show: i64 = sqlx::query("INSERT INTO shows (title, added_at) VALUES ('Bake Off', 't')")
            .execute(&state.db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
        let real = seed_media_file(state, "/media/tv/Bake Off/S12E02.mkv").await;
        let copy = seed_media_file(state, "/media/tv/Bake Off/S05E02.mkv").await;
        for (season, episode, title, file) in
            [(12, 2, "Biscuit Week", real), (5, 2, "Biscuits", copy)]
        {
            sqlx::query("INSERT INTO episodes (show_id, season, episode, title, file_id) VALUES (?, ?, ?, ?, ?)")
                .bind(show)
                .bind(season)
                .bind(episode)
                .bind(title)
                .bind(file)
                .execute(&state.db.pool)
                .await
                .unwrap();
        }
        let (a, b) = (real.min(copy), real.max(copy));
        sqlx::query(
            "INSERT INTO episode_duplicate_flags \
             (file_id, other_file_id, show_id, rule, ber_a, ber_b, offset_ms, detected_at) \
             VALUES (?, ?, ?, ?, 0.08, 0.11, 0, 't')",
        )
        .bind(a)
        .bind(b)
        .bind(show)
        .bind(crate::dup_gate::FINGERPRINT_RULE)
        .execute(&state.db.pool)
        .await
        .unwrap();
        (a, b)
    }

    #[tokio::test]
    async fn duplicates_lists_both_slots_for_an_admin_only() {
        let secret = "dup-secret";
        let state = test_state_enforce(secret).await;
        let (a, b) = seed_flagged_pair(&state).await;
        // The text gate flagged the S05E02 file too: its text is S12E02's.
        sqlx::query(
            "INSERT INTO episode_text_flags (file_id, show_id, rule, slot_season, slot_episode, \
             text_season, text_episode, score, runner_up, terms, source, detected_at) \
             SELECT e.file_id, e.show_id, ?, 5, 2, 12, 2, 9.5, 2.25, '[\"biscuit\"]', 'sidecar', 't' \
             FROM episodes e WHERE e.season = 5",
        )
        .bind(crate::scanner::text_gate::TEXT_RULE)
        .execute(&state.db.pool)
        .await
        .unwrap();
        let app = crate::build_router(state);

        let user = app
            .clone()
            .oneshot(bearer_req(
                "GET",
                "/api/media/duplicates",
                &signed_principal(secret, "user"),
            ))
            .await
            .unwrap();
        assert_eq!(user.status(), StatusCode::UNAUTHORIZED);

        let admin = app
            .oneshot(bearer_req(
                "GET",
                "/api/media/duplicates",
                &signed_principal(secret, "admin"),
            ))
            .await
            .unwrap();
        assert_eq!(admin.status(), StatusCode::OK);
        let body = body_json(admin).await;
        let flags = body["flags"].as_array().unwrap();
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0]["show"], "Bake Off");
        assert_eq!(flags[0]["a"]["file_id"], a);
        assert_eq!(flags[0]["b"]["file_id"], b);
        let slots: Vec<String> = [&flags[0]["a"], &flags[0]["b"]]
            .iter()
            .map(|side| {
                let s = &side["slots"][0];
                format!(
                    "S{:02}E{:02} {}",
                    s["season"].as_i64().unwrap(),
                    s["episode"].as_i64().unwrap(),
                    s["title"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(slots, ["S12E02 Biscuit Week", "S05E02 Biscuits"]);
        let text = body["text_flags"].as_array().unwrap();
        assert_eq!(text.len(), 1);
        assert_eq!(text[0]["slot"], json!({ "season": 5, "episode": 2 }));
        assert_eq!(
            text[0]["text_matches"],
            json!({ "season": 12, "episode": 2 })
        );
        assert_eq!(text[0]["terms"], json!(["biscuit"]));
        assert_eq!(text[0]["file"]["path"], "/media/tv/Bake Off/S05E02.mkv");
        assert_eq!(body["coverage"]["episode_files"], 2);
        assert_eq!(body["coverage"]["pending"], 2, "no fingerprints stored yet");
    }
}
