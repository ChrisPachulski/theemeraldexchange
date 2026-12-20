//! The household's hand-made collections. Every signed-in member lists and
//! opens every collection; only its maker (`collections.sub`) or an admin
//! renames, deletes, adds or removes titles, and anyone else gets 403. Names
//! are unique across the household (migration 0026). Playlists share
//! [`super::stores`] but stay private to their member.

use std::collections::HashMap;

use super::catalog::{fetch_movie_meta, fetch_title_meta};
use super::stores::*;
use super::*;

/// Whether the verified principal is an admin. Only claims count, so in the
/// `Off` posture (local dev, `?sub=`) nobody is and the maker alone edits.
fn is_admin(claims: &Option<InternalClaims>) -> bool {
    claims.as_ref().is_some_and(|c| c.role == "admin")
}

/// 404 unless collection `id` exists; 403 unless `sub` made it or `admin`.
/// Returns the maker's sub: the shared store statements are scoped by owner,
/// so passing the maker lets them act whoever edits. A departed member's
/// collections keep their sub and stay editable by admins.
async fn collection_editor(state: &AppState, id: i64, sub: &str, admin: bool) -> AppResult<String> {
    let owner: String = sqlx::query_scalar("SELECT sub FROM collections WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.db.pool)
        .await?
        .ok_or(AppError::NotFound)?;
    if owner == sub || admin {
        Ok(owner)
    } else {
        Err(AppError::Forbidden(
            "only the collection's maker or an admin can change it".into(),
        ))
    }
}

/// Most poster paths a list row carries (the tile mosaic).
const MOSAIC_POSTERS: usize = 4;

/// List rows for every collection, or only collection `only`: id, name,
/// created_at, updated_at, item_count, movie_count and show_count (titles
/// still in the library), up to [`MOSAIC_POSTERS`] non-null poster paths in
/// the order the titles were added, and whether the caller may edit it.
async fn collection_rows(
    state: &AppState,
    sub: &str,
    admin: bool,
    only: Option<i64>,
) -> AppResult<Vec<Value>> {
    type Row = (i64, String, String, String, String, i64, i64, i64);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT c.id, c.name, c.sub, c.created_at, c.updated_at, \
         (SELECT COUNT(*) FROM collection_items i WHERE i.collection_id = c.id), \
         (SELECT COUNT(*) FROM collection_items i JOIN movies m ON m.id = i.media_id \
          WHERE i.collection_id = c.id AND i.media_kind = 'movie'), \
         (SELECT COUNT(*) FROM collection_items i JOIN shows s ON s.id = i.media_id \
          WHERE i.collection_id = c.id AND i.media_kind = 'show') \
         FROM collections c WHERE ?1 IS NULL OR c.id = ?1 \
         ORDER BY c.name COLLATE NOCASE",
    )
    .bind(only)
    .fetch_all(&state.db.pool)
    .await?;
    let posters: Vec<(i64, String)> = sqlx::query_as(
        "SELECT i.collection_id, COALESCE(m.poster_path, s.poster_path) \
         FROM collection_items i \
         LEFT JOIN movies m ON i.media_kind = 'movie' AND m.id = i.media_id \
         LEFT JOIN shows s ON i.media_kind = 'show' AND s.id = i.media_id \
         WHERE (?1 IS NULL OR i.collection_id = ?1) \
         AND COALESCE(m.poster_path, s.poster_path) IS NOT NULL \
         ORDER BY i.collection_id, i.added_at, i.rowid",
    )
    .bind(only)
    .fetch_all(&state.db.pool)
    .await?;
    let mut mosaic: HashMap<i64, Vec<String>> = HashMap::new();
    for (id, poster) in posters {
        let paths = mosaic.entry(id).or_default();
        if paths.len() < MOSAIC_POSTERS {
            paths.push(poster);
        }
    }
    Ok(rows
        .into_iter()
        .map(
            |(id, name, owner, created_at, updated_at, item_count, movie_count, show_count)| {
                json!({
                    "id": id,
                    "name": name,
                    "created_at": created_at,
                    "updated_at": updated_at,
                    "item_count": item_count,
                    "movie_count": movie_count,
                    "show_count": show_count,
                    "poster_paths": mosaic.remove(&id).unwrap_or_default(),
                    "can_edit": owner == sub || admin,
                })
            },
        )
        .collect())
}

pub(super) async fn list_collections(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<WatchQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let items = collection_rows(&state, &sub, is_admin(&claims), None).await?;
    Ok(Json(json!({ "items": items })))
}

/// Make a collection owned by the caller; answers its list row.
pub(super) async fn create_collection(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<WatchQuery>,
    Json(body): Json<NameBody>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let Json(made) = store_create(&state, &COLLECTION_STORE, &sub, &body.name).await?;
    let id = made["id"]
        .as_i64()
        .ok_or_else(|| AppError::Internal("created collection has no id".into()))?;
    collection_rows(&state, &sub, is_admin(&claims), Some(id))
        .await?
        .pop()
        .map(Json)
        .ok_or(AppError::NotFound)
}

pub(super) async fn get_collection(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<i64>,
    Query(q): Query<WatchQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let (name, owner, created_at, updated_at): (String, String, String, String) =
        sqlx::query_as("SELECT name, sub, created_at, updated_at FROM collections WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db.pool)
            .await?
            .ok_or(AppError::NotFound)?;
    let rows: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT media_kind, media_id, added_at FROM collection_items \
         WHERE collection_id = ? ORDER BY added_at",
    )
    .bind(id)
    .fetch_all(&state.db.pool)
    .await?;

    let movie_ids: Vec<i64> = rows
        .iter()
        .filter(|r| r.0 == "movie")
        .map(|r| r.1)
        .collect();
    let show_ids: Vec<i64> = rows.iter().filter(|r| r.0 == "show").map(|r| r.1).collect();
    let movie_meta = fetch_movie_meta(&state, &movie_ids).await?;
    let show_meta = fetch_title_meta(&state, "shows", &show_ids).await?;

    let items: Vec<Value> = rows
        .iter()
        .map(|(media_kind, media_id, added_at)| {
            let mut v = json!({
                "media_kind": media_kind,
                "media_id": media_id,
                "added_at": added_at,
            });
            let obj = v.as_object_mut().expect("json object");
            let meta = match media_kind.as_str() {
                "movie" => movie_meta.get(media_id),
                "show" => show_meta.get(media_id),
                _ => None,
            };
            if let Some(title_meta) = meta {
                obj.insert("title".into(), json!(title_meta.title));
                obj.insert("poster_path".into(), json!(title_meta.poster_path));
                obj.insert("poster_blurhash".into(), json!(title_meta.blurhash));
            }
            v
        })
        .collect();

    Ok(Json(json!({
        "id": id,
        "name": name,
        "created_at": created_at,
        "updated_at": updated_at,
        "items": items,
        "can_edit": owner == sub || is_admin(&claims),
    })))
}

pub(super) async fn rename_collection(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<i64>,
    Query(q): Query<WatchQuery>,
    Json(body): Json<NameBody>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let owner = collection_editor(&state, id, &sub, is_admin(&claims)).await?;
    store_rename(&state, &COLLECTION_STORE, id, &owner, &body.name).await
}

pub(super) async fn delete_collection(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<i64>,
    Query(q): Query<WatchQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let owner = collection_editor(&state, id, &sub, is_admin(&claims)).await?;
    store_delete(&state, &COLLECTION_STORE, id, &owner).await
}

pub(super) async fn add_collection_item(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<i64>,
    Query(q): Query<WatchQuery>,
    Json(body): Json<ListItemBody>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let owner = collection_editor(&state, id, &sub, is_admin(&claims)).await?;
    store_add_item(&state, &COLLECTION_STORE, id, &owner, &body).await
}

pub(super) async fn delete_collection_item(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<i64>,
    Query(q): Query<ListItemQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let owner = collection_editor(&state, id, &sub, is_admin(&claims)).await?;
    store_remove_item(
        &state,
        &COLLECTION_STORE,
        id,
        &owner,
        &q.media_kind,
        q.media_id,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;

    use tower::ServiceExt;

    #[tokio::test]
    async fn collection_round_trips_with_show_enrichment() {
        let state = test_state().await;
        let f = seed_media_file(&state, "/lib/c1.mp4").await;
        let movie_id = seed_movie_for_file(&state, f).await;
        let show_id: i64 =
            sqlx::query("INSERT INTO shows (title, added_at, poster_path) VALUES (?, ?, ?)")
                .bind("Show Piece")
                .bind("2026-01-01T00:00:00Z")
                .bind("/poster.jpg")
                .execute(&state.db.pool)
                .await
                .unwrap()
                .last_insert_rowid();
        let app = crate::build_router(state);

        let cid = body_json(
            app.clone()
                .oneshot(json_req(
                    "POST",
                    "/api/media/collections?sub=plex:1",
                    json!({ "name": "Favorites" }).to_string(),
                ))
                .await
                .unwrap(),
        )
        .await["id"]
            .as_i64()
            .unwrap();

        for (kind, id) in [("movie", movie_id), ("show", show_id)] {
            let add = app
                .clone()
                .oneshot(json_req(
                    "POST",
                    format!("/api/media/collections/{cid}/items?sub=plex:1"),
                    json!({ "media_kind": kind, "media_id": id }).to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(add.status(), StatusCode::OK);
        }

        let v = body_json(
            app.clone()
                .oneshot(req(
                    "GET",
                    format!("/api/media/collections/{cid}?sub=plex:1"),
                ))
                .await
                .unwrap(),
        )
        .await;
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        let show_item = items
            .iter()
            .find(|i| i["media_kind"] == "show")
            .expect("show item present");
        assert_eq!(show_item["title"], "Show Piece");
        assert_eq!(show_item["poster_path"], "/poster.jpg");

        // Episodes are not a collection kind → 400.
        let bad = app
            .oneshot(json_req(
                "POST",
                format!("/api/media/collections/{cid}/items?sub=plex:1"),
                json!({ "media_kind": "episode", "media_id": 1 }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }

    async fn call(
        app: &axum::Router,
        method: &str,
        uri: String,
        body: Option<Value>,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut b = axum::http::Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        let req = match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(axum::body::Body::from(v.to_string())),
            None => b.body(axum::body::Body::empty()),
        }
        .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn seed_movie_with_poster(state: &AppState, path: &str, poster: Option<&str>) -> i64 {
        let f = seed_media_file(state, path).await;
        let id = seed_movie_for_file(state, f).await;
        sqlx::query("UPDATE movies SET poster_path = ? WHERE id = ?")
            .bind(poster)
            .bind(id)
            .execute(&state.db.pool)
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn every_member_sees_every_collection_and_only_the_maker_edits() {
        let state = test_state().await;
        let m0 = seed_movie_with_poster(&state, "/lib/m0.mkv", Some("/m0.jpg")).await;
        let bare = seed_movie_with_poster(&state, "/lib/bare.mkv", None).await;
        let m1 = seed_movie_with_poster(&state, "/lib/m1.mkv", Some("/m1.jpg")).await;
        let show: i64 = sqlx::query(
            "INSERT INTO shows (title, added_at, poster_path) VALUES ('S', 't', '/s.jpg')",
        )
        .execute(&state.db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let m2 = seed_movie_with_poster(&state, "/lib/m2.mkv", Some("/m2.jpg")).await;
        let m3 = seed_movie_with_poster(&state, "/lib/m3.mkv", Some("/m3.jpg")).await;
        let app = crate::build_router(state);

        let (status, made) = call(
            &app,
            "POST",
            "/api/media/collections?sub=plex:1".into(),
            Some(json!({ "name": "Christmas" })),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let cid = made["id"].as_i64().unwrap();
        assert_eq!(made["name"], "Christmas");
        assert_eq!(made["can_edit"], true);
        assert_eq!(made["item_count"], 0);
        assert_eq!(made["movie_count"], 0);
        assert_eq!(made["show_count"], 0);
        assert_eq!(made["poster_paths"], json!([]));
        assert!(made["created_at"].is_string() && made["updated_at"].is_string());

        for (kind, id) in [
            ("movie", m0),
            ("movie", bare),
            ("movie", m1),
            ("show", show),
            ("movie", m2),
            ("movie", m3),
        ] {
            let (status, _) = call(
                &app,
                "POST",
                format!("/api/media/collections/{cid}/items?sub=plex:1"),
                Some(json!({ "media_kind": kind, "media_id": id })),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }

        for (sub, can_edit) in [("plex:1", true), ("plex:2", false)] {
            let (_, list) = call(
                &app,
                "GET",
                format!("/api/media/collections?sub={sub}"),
                None,
                None,
            )
            .await;
            let rows = list["items"].as_array().unwrap();
            assert_eq!(rows.len(), 1, "{sub}");
            let row = &rows[0];
            assert_eq!(row["id"], cid);
            assert_eq!(row["item_count"], 6);
            assert_eq!(row["movie_count"], 5);
            assert_eq!(row["show_count"], 1);
            assert_eq!(
                row["poster_paths"],
                json!(["/m0.jpg", "/m1.jpg", "/s.jpg", "/m2.jpg"])
            );
            assert_eq!(row["can_edit"], can_edit, "{sub}");

            let (status, detail) = call(
                &app,
                "GET",
                format!("/api/media/collections/{cid}?sub={sub}"),
                None,
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(detail["items"].as_array().unwrap().len(), 6);
            assert_eq!(detail["can_edit"], can_edit, "{sub}");
        }

        // Another member reads but cannot change it.
        let q = "sub=plex:2";
        for (method, uri, body) in [
            (
                "PUT",
                format!("/api/media/collections/{cid}?{q}"),
                Some(json!({ "name": "Mine" })),
            ),
            ("DELETE", format!("/api/media/collections/{cid}?{q}"), None),
            (
                "POST",
                format!("/api/media/collections/{cid}/items?{q}"),
                Some(json!({ "media_kind": "movie", "media_id": m0 })),
            ),
            (
                "DELETE",
                format!("/api/media/collections/{cid}/items?{q}&media_kind=movie&media_id={m0}"),
                None,
            ),
        ] {
            let (status, _) = call(&app, method, uri.clone(), body, None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        }
        let (_, detail) = call(
            &app,
            "GET",
            format!("/api/media/collections/{cid}?{q}"),
            None,
            None,
        )
        .await;
        assert_eq!(detail["name"], "Christmas");
        assert_eq!(detail["items"].as_array().unwrap().len(), 6);

        // One name per household, whatever the case.
        let (status, _) = call(
            &app,
            "POST",
            "/api/media/collections?sub=plex:2".into(),
            Some(json!({ "name": "christmas" })),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(
            &app,
            "DELETE",
            "/api/media/collections/4242?sub=plex:1".into(),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // The maker still can.
        let (status, _) = call(
            &app,
            "PUT",
            format!("/api/media/collections/{cid}?sub=plex:1"),
            Some(json!({ "name": "Holidays" })),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(
            &app,
            "DELETE",
            format!("/api/media/collections/{cid}?sub=plex:1"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, list) = call(
            &app,
            "GET",
            "/api/media/collections?sub=plex:2".into(),
            None,
            None,
        )
        .await;
        assert_eq!(list["items"], json!([]));
    }

    #[tokio::test]
    async fn an_admin_edits_any_collection_including_a_departed_members() {
        const SECRET: &str = "collections-test-secret-0123456789abcdef";
        let state = test_state_enforce(SECRET).await;
        let movie = seed_movie_with_poster(&state, "/lib/a.mkv", Some("/a.jpg")).await;
        // Account deletion leaves a member's collections behind under their sub.
        let orphan: i64 = sqlx::query(
            "INSERT INTO collections (sub, name, created_at, updated_at) \
             VALUES ('plex:gone', 'Ghibli', 't', 't')",
        )
        .execute(&state.db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let app = crate::build_router(state);
        let maker = signed_principal_for(SECRET, "user", "plex:maker");
        let other = signed_principal_for(SECRET, "user", "plex:other");
        let admin = signed_principal_for(SECRET, "admin", "plex:admin");

        let (status, made) = call(
            &app,
            "POST",
            "/api/media/collections".into(),
            Some(json!({ "name": "Marvel" })),
            Some(&maker),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mine = made["id"].as_i64().unwrap();

        let can_edit = |list: &Value| -> Vec<(i64, bool)> {
            list["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| (r["id"].as_i64().unwrap(), r["can_edit"].as_bool().unwrap()))
                .collect()
        };
        let (_, list) = call(
            &app,
            "GET",
            "/api/media/collections".into(),
            None,
            Some(&maker),
        )
        .await;
        assert_eq!(can_edit(&list), vec![(orphan, false), (mine, true)]);
        let (_, list) = call(
            &app,
            "GET",
            "/api/media/collections".into(),
            None,
            Some(&admin),
        )
        .await;
        assert_eq!(can_edit(&list), vec![(orphan, true), (mine, true)]);

        let (status, _) = call(
            &app,
            "PUT",
            format!("/api/media/collections/{mine}"),
            Some(json!({ "name": "Not yours" })),
            Some(&other),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        for id in [orphan, mine] {
            let item = json!({ "media_kind": "movie", "media_id": movie });
            let steps = [
                (
                    "PUT",
                    format!("/api/media/collections/{id}"),
                    Some(json!({ "name": format!("Renamed {id}") })),
                ),
                (
                    "POST",
                    format!("/api/media/collections/{id}/items"),
                    Some(item),
                ),
                (
                    "DELETE",
                    format!("/api/media/collections/{id}/items?media_kind=movie&media_id={movie}"),
                    None,
                ),
                ("DELETE", format!("/api/media/collections/{id}"), None),
            ];
            for (method, uri, body) in steps {
                let (status, _) = call(&app, method, uri.clone(), body, Some(&admin)).await;
                assert_eq!(status, StatusCode::OK, "admin {method} {uri}");
            }
        }
        let (_, list) = call(
            &app,
            "GET",
            "/api/media/collections".into(),
            None,
            Some(&other),
        )
        .await;
        assert_eq!(list["items"], json!([]));
    }

    #[tokio::test]
    async fn playlists_stay_private_to_their_member() {
        let state = test_state().await;
        let app = crate::build_router(state);
        let (status, made) = call(
            &app,
            "POST",
            "/api/media/playlists?sub=plex:1".into(),
            Some(json!({ "name": "Mine" })),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let pid = made["id"].as_i64().unwrap();
        let (_, list) = call(
            &app,
            "GET",
            "/api/media/playlists?sub=plex:2".into(),
            None,
            None,
        )
        .await;
        assert_eq!(list["items"], json!([]));
        for (method, uri) in [
            ("GET", format!("/api/media/playlists/{pid}?sub=plex:2")),
            ("DELETE", format!("/api/media/playlists/{pid}?sub=plex:2")),
        ] {
            let (status, _) = call(&app, method, uri, None, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        // The same name is free for another member's playlist.
        let (status, _) = call(
            &app,
            "POST",
            "/api/media/playlists?sub=plex:2".into(),
            Some(json!({ "name": "Mine" })),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
}
