//! Spoken-language checks (`lang_gate`): the read side of the gate. Admin
//! only, because it lists library paths. Read-only: a flag is evidence for a
//! person, and replacing the file happens in Sonarr or Radarr, never here.

use super::*;

/// `(file_id, path, verdict, language_tag, original_language, expected, majority, windows_json, error, checked_at)`.
type CheckRow = (
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    String,
    Option<String>,
    String,
);

#[derive(Debug, Deserialize)]
pub(super) struct LanguageQuery {
    /// One verdict to list; default: the flags (`mismatch`, `untagged_foreign`,
    /// `not_english`).
    pub verdict: Option<String>,
}

/// Which episode slots or movie a file backs.
async fn title_of(state: &AppState, file_id: i64) -> AppResult<Value> {
    let slots: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT s.title, e.season, e.episode FROM episodes e JOIN shows s ON s.id = e.show_id \
         WHERE e.file_id = ? ORDER BY e.season, e.episode",
    )
    .bind(file_id)
    .fetch_all(&state.db.pool)
    .await?;
    if !slots.is_empty() {
        return Ok(json!({
            "kind": "episode",
            "show": slots[0].0,
            "slots": slots
                .iter()
                .map(|(_, season, episode)| json!({ "season": season, "episode": episode }))
                .collect::<Vec<_>>(),
        }));
    }
    let movie: Option<(String, Option<i64>)> =
        sqlx::query_as("SELECT title, year FROM movies WHERE file_id = ? LIMIT 1")
            .bind(file_id)
            .fetch_optional(&state.db.pool)
            .await?;
    Ok(match movie {
        Some((title, year)) => json!({ "kind": "movie", "title": title, "year": year }),
        None => Value::Null,
    })
}

/// `GET /api/media/language-checks`: the flagged files (or every file with one
/// `?verdict=`), with what was heard, plus how far the gate has got.
pub(super) async fn list_language_checks(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<LanguageQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;

    let counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT verdict, COUNT(*) FROM media_language_checks lc \
         JOIN media_files mf ON mf.id = lc.file_id \
         WHERE lc.rule = ? AND lc.size_bytes = mf.size_bytes AND lc.mtime = mf.mtime \
         GROUP BY verdict",
    )
    .bind(crate::lang_gate::LANGUAGE_RULE)
    .fetch_all(&state.db.pool)
    .await?;
    let pending = crate::lang_gate::pending_count(&state.db).await?;
    let verdicts: Vec<String> = match q.verdict.as_deref().map(str::trim) {
        Some(v) if !v.is_empty() => vec![v.to_string()],
        _ => vec![
            "mismatch".into(),
            "untagged_foreign".into(),
            "not_english".into(),
        ],
    };

    let rows: Vec<CheckRow> = sqlx::query_as(
        "SELECT lc.file_id, mf.path, lc.verdict, lc.language_tag, lc.original_language, \
         lc.expected, lc.majority, \
         lc.windows_json, lc.error, lc.checked_at \
         FROM media_language_checks lc JOIN media_files mf ON mf.id = lc.file_id \
         WHERE lc.rule = ? AND lc.size_bytes = mf.size_bytes AND lc.mtime = mf.mtime \
         AND lc.verdict IN (SELECT value FROM json_each(?)) \
         ORDER BY mf.path",
    )
    .bind(crate::lang_gate::LANGUAGE_RULE)
    .bind(serde_json::to_string(&verdicts).unwrap_or_else(|_| "[]".into()))
    .fetch_all(&state.db.pool)
    .await?;
    let mut checks = Vec::with_capacity(rows.len());
    for (file_id, path, verdict, tag, original, expected, majority, windows, error, checked_at) in
        rows
    {
        checks.push(json!({
            "file_id": file_id,
            "path": path,
            "verdict": verdict,
            "language_tag": tag,
            "original_language": original,
            "expected": expected,
            "majority": majority,
            "windows": serde_json::from_str::<Value>(&windows).unwrap_or(Value::Null),
            "error": error,
            "checked_at": checked_at,
            "title": title_of(&state, file_id).await?,
        }));
    }

    let mut coverage = serde_json::Map::new();
    let mut checked = 0;
    for (verdict, n) in counts {
        checked += n;
        coverage.insert(verdict, json!(n));
    }
    coverage.insert("checked".into(), json!(checked));
    coverage.insert("pending".into(), json!(pending));
    Ok(Json(json!({
        "rule": crate::lang_gate::LANGUAGE_RULE,
        "coverage": coverage,
        "checks": checks,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;

    async fn seed_check(state: &AppState, file_id: i64, verdict: &str) {
        sqlx::query(
            "INSERT INTO media_language_checks \
             (file_id, rule, size_bytes, mtime, audio_stream, language_tag, expected, majority, \
              verdict, windows_json, error, checked_at) \
             SELECT id, ?, size_bytes, mtime, 0, 'eng', 'en', 'he', ?, \
             '[{\"start_ms\":360000,\"len_ms\":30000,\"language\":\"he\",\"probability\":0.8,\"error\":null}]', \
             NULL, 't' FROM media_files WHERE id = ?",
        )
        .bind(crate::lang_gate::LANGUAGE_RULE)
        .bind(verdict)
        .bind(file_id)
        .execute(&state.db.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn language_checks_list_flags_for_an_admin_only() {
        let secret = "lang-secret";
        let state = test_state_enforce(secret).await;
        let show: i64 = sqlx::query("INSERT INTO shows (title, added_at) VALUES ('Dora', 't')")
            .execute(&state.db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
        let heb = seed_media_file(&state, "/media/tv/Dora/S01E02.mkv").await;
        let eng = seed_media_file(&state, "/media/tv/Dora/S01E03.mkv").await;
        let unchecked = seed_media_file(&state, "/media/tv/Dora/S01E04.mkv").await;
        for (episode, file) in [(2, heb), (3, eng), (4, unchecked)] {
            sqlx::query("INSERT INTO episodes (show_id, season, episode, title, file_id) VALUES (?, 1, ?, 't', ?)")
                .bind(show)
                .bind(episode)
                .bind(file)
                .execute(&state.db.pool)
                .await
                .unwrap();
        }
        seed_check(&state, heb, "mismatch").await;
        seed_check(&state, eng, "ok").await;
        let app = crate::build_router(state);

        let user = app
            .clone()
            .oneshot(bearer_req(
                "GET",
                "/api/media/language-checks",
                &signed_principal(secret, "user"),
            ))
            .await
            .unwrap();
        assert_eq!(user.status(), StatusCode::UNAUTHORIZED);

        let admin = app
            .clone()
            .oneshot(bearer_req(
                "GET",
                "/api/media/language-checks",
                &signed_principal(secret, "admin"),
            ))
            .await
            .unwrap();
        assert_eq!(admin.status(), StatusCode::OK);
        let body = body_json(admin).await;
        let checks = body["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0]["file_id"], heb);
        assert_eq!(checks[0]["verdict"], "mismatch");
        assert_eq!(checks[0]["windows"][0]["language"], "he");
        assert_eq!(checks[0]["title"]["show"], "Dora");
        assert_eq!(checks[0]["title"]["slots"][0]["episode"], 2);
        assert_eq!(body["coverage"]["checked"], 2);
        assert_eq!(body["coverage"]["mismatch"], 1);
        assert_eq!(body["coverage"]["pending"], 1);

        let ok = app
            .oneshot(bearer_req(
                "GET",
                "/api/media/language-checks?verdict=ok",
                &signed_principal(secret, "admin"),
            ))
            .await
            .unwrap();
        let body = body_json(ok).await;
        assert_eq!(body["checks"][0]["file_id"], eng);
    }
}
