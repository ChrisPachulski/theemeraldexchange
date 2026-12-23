//! The second reading's dry-run list (`scanner::second_reading`,
//! `MEDIA_SECOND_READING`): the read side. Admin only, because it lists
//! library paths. Read-only: a proposal is applied by setting the mode to
//! `on`, never here.

use super::*;

/// One row of `second_reading_proposals`, in column order.
#[derive(sqlx::FromRow)]
struct ProposalRow {
    path: String,
    kind: String,
    standing_title: Option<String>,
    standing_year: Option<i64>,
    standing_season: Option<i64>,
    standing_episode: Option<i64>,
    proposed_title: Option<String>,
    proposed_year: Option<i64>,
    proposed_season: Option<i64>,
    proposed_episode: Option<i64>,
    proposed_tmdb_id: Option<i64>,
    proposed_tmdb_title: Option<String>,
    standing_tmdb_id: Option<i64>,
    first_seen: String,
    last_seen: String,
}

/// `GET /api/media/second-reading`: the mode, every open proposal (what
/// stands today and what the second reading would make of it) and how many
/// there are of each kind.
pub(super) async fn list_second_reading(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    require_admin(&claims, &state.config.principal_mode)?;

    let rows: Vec<ProposalRow> = sqlx::query_as(
        "SELECT path, kind, standing_title, standing_year, standing_season, standing_episode, \
         proposed_title, proposed_year, proposed_season, proposed_episode, proposed_tmdb_id, \
         proposed_tmdb_title, standing_tmdb_id, first_seen, last_seen \
         FROM second_reading_proposals ORDER BY kind, path",
    )
    .fetch_all(&state.db.pool)
    .await?;
    let counts = crate::scanner::second_reading::counts(&state.db).await?;
    let proposals: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "path": r.path,
                "kind": r.kind,
                // A title that holds a match is proposed another by its
                // files' length (or, for a film, a second search); one
                // without is proposed its first.
                "moves_match": r.standing_tmdb_id.is_some(),
                "standing_tmdb_id": r.standing_tmdb_id,
                "standing": {
                    "title": r.standing_title,
                    "year": r.standing_year,
                    "season": r.standing_season,
                    "episode": r.standing_episode,
                },
                "proposed": {
                    "title": r.proposed_title,
                    "year": r.proposed_year,
                    "season": r.proposed_season,
                    "episode": r.proposed_episode,
                    "tmdb_id": r.proposed_tmdb_id,
                    "tmdb_title": r.proposed_tmdb_title,
                },
                "first_seen": r.first_seen,
                "last_seen": r.last_seen,
            })
        })
        .collect();
    Ok(Json(json!({
        "mode": state.tmdb.second_reading().as_str(),
        "counts": {
            "episode": counts.episode,
            "film": counts.film,
            "show": counts.show,
            "total": counts.episode + counts.film + counts.show,
        },
        "proposals": proposals,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;

    #[tokio::test]
    async fn second_reading_lists_proposals_for_an_admin_only() {
        let secret = "second-reading-secret";
        let state = test_state_enforce(secret).await;
        sqlx::query(
            "INSERT INTO second_reading_proposals (path, kind, standing_title, standing_season, \
             standing_episode, proposed_title, proposed_season, proposed_episode, first_seen, \
             last_seen) VALUES ('/media/tv/Glass Harbor/Season 2/Glass Harbor 07.mkv', 'episode', \
             'Glass Harbor', 0, 0, 'Glass Harbor', 2, 7, 't1', 't2')",
        )
        .execute(&state.db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO second_reading_proposals (path, kind, standing_title, proposed_title, \
             proposed_year, proposed_tmdb_id, proposed_tmdb_title, first_seen, last_seen) \
             VALUES ('/media/films/Tallow.Street.TRUEFRENCH.avi', 'film', \
             'Tallow Street TRUEFRENCH', 'Tallow Street', 2011, 5150, 'Tallow Street', 't1', 't1')",
        )
        .execute(&state.db.pool)
        .await
        .unwrap();
        let app = crate::build_router(state);

        let user = app
            .clone()
            .oneshot(bearer_req(
                "GET",
                "/api/media/second-reading",
                &signed_principal(secret, "user"),
            ))
            .await
            .unwrap();
        assert_eq!(user.status(), StatusCode::UNAUTHORIZED);

        let admin = app
            .oneshot(bearer_req(
                "GET",
                "/api/media/second-reading",
                &signed_principal(secret, "admin"),
            ))
            .await
            .unwrap();
        assert_eq!(admin.status(), StatusCode::OK);
        let body = body_json(admin).await;
        // A client the mode was never set on reads nothing twice.
        assert_eq!(body["mode"], "off");
        assert_eq!(
            body["counts"],
            json!({ "episode": 1, "film": 1, "show": 0, "total": 2 })
        );
        let rows = body["proposals"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["kind"], "episode");
        assert_eq!(
            rows[0]["standing"],
            json!({ "title": "Glass Harbor", "year": null, "season": 0, "episode": 0 })
        );
        assert_eq!(rows[0]["proposed"]["season"], 2);
        assert_eq!(rows[0]["proposed"]["episode"], 7);
        assert_eq!(rows[0]["first_seen"], "t1");
        assert_eq!(rows[0]["last_seen"], "t2");
        assert_eq!(rows[1]["kind"], "film");
        assert_eq!(rows[1]["proposed"]["tmdb_id"], 5150);
        assert_eq!(rows[1]["proposed"]["tmdb_title"], "Tallow Street");
        assert_eq!(rows[1]["proposed"]["year"], 2011);
    }
}
