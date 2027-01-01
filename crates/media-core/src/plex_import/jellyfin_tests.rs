//! The fixtures are written by hand in the shapes of Jellyfin's published
//! OpenAPI document (UserDto, BaseItemDtoQueryResult); no server was asked.

use chrono::{TimeZone, Utc};

use super::*;
use crate::plex_import::{Options, apply_watch, preview_watch};

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("../../tests/fixtures/jellyfin/", $name))
    };
}

const SUB: &str = "local:01ROBIN";

fn listed() -> Vec<Item> {
    [
        fixture!("series.json"),
        fixture!("played.json"),
        fixture!("resumable.json"),
        fixture!("favorites.json"),
    ]
    .iter()
    .flat_map(|text| serde_json::from_str::<Page>(text).unwrap().items)
    .collect()
}

struct Here {
    _dir: tempfile::TempDir,
    conn: sqlx::pool::PoolConnection<sqlx::Sqlite>,
    library: Library,
}

async fn here() -> Here {
    let dir = tempfile::tempdir().unwrap();
    let pool = crate::db::Db::connect(dir.path().join("media.db").to_str().unwrap())
        .await
        .unwrap()
        .pool;
    let mut conn = pool.acquire().await.unwrap();
    sqlx::raw_sql(fixture!("library.sql"))
        .execute(&mut *conn)
        .await
        .unwrap();
    let library = Library::load(&mut conn).await.unwrap();
    Here {
        _dir: dir,
        conn,
        library,
    }
}

fn options(old_positions: bool) -> Options {
    Options {
        now: Utc.with_ymd_and_hms(2026, 12, 31, 0, 0, 0).unwrap(),
        old_positions,
    }
}

type Row = (String, i64, i64, String, i64);

async fn rows(h: &mut Here) -> Vec<Row> {
    sqlx::query_as(
        "SELECT media_kind, media_id, position_secs, watched_at, completed \
         FROM media_watch_state WHERE sub = ? ORDER BY 1, 2",
    )
    .bind(SUB)
    .fetch_all(&mut *h.conn)
    .await
    .unwrap()
}

#[tokio::test]
async fn watch_state_lands_on_the_titles_the_ids_name() {
    let mut h = here().await;
    let m = match_items(&mut h.conn, &h.library, &listed())
        .await
        .unwrap();
    // Heat, both halves of the double episode, the renumbered episode by its
    // file, and the two half-played ones; Heat and the double are listed twice.
    assert_eq!((m.history.titles, m.history.found()), (11, 5));
    assert_eq!((m.history.repeated, m.history.undated), (1, 1));

    let sum = preview_watch(&mut h.conn, SUB, &m.history, &options(false))
        .await
        .unwrap();
    assert_eq!((sum.watched, sum.resume, sum.old_positions), (4, 1, 1));
    assert!(rows(&mut h).await.is_empty(), "a preview writes nothing");

    let opts = options(true);
    let sum = apply_watch(&mut h.conn, SUB, &m.history, &h.library.durations, &opts)
        .await
        .unwrap();
    assert_eq!((sum.watched, sum.resume), (4, 2));
    let row = |kind: &str, id, pos, at: &str, done| (kind.into(), id, pos, at.into(), done);
    // The undated double gets the day Jellyfin added it. Renumbered's first
    // episode there is the file that is the second here.
    assert_eq!(
        rows(&mut h).await,
        [
            row("episode", 1, 0, "2025-02-01T10:00:00+00:00", 1),
            row("episode", 2, 0, "2025-02-01T10:00:00+00:00", 1),
            row("episode", 3, 600, "2026-05-01T00:00:00+00:00", 0),
            row("episode", 5, 0, "2026-03-01T00:00:00+00:00", 1),
            row("movie", 1, 0, "2026-11-02T20:15:30+00:00", 1),
            row("movie", 4, 3600, "2026-12-20T21:00:00+00:00", 0),
        ]
    );

    let again = apply_watch(&mut h.conn, SUB, &m.history, &h.library.durations, &opts)
        .await
        .unwrap();
    assert_eq!((again.writes(), again.already), (0, 6));
}

#[tokio::test]
async fn a_title_without_a_shared_id_is_listed_and_never_guessed() {
    let mut h = here().await;
    let m = match_items(&mut h.conn, &h.library, &listed())
        .await
        .unwrap();
    let got: Vec<_> = m
        .unmatched
        .iter()
        .map(|u| (u.what, u.title.as_str(), u.season.zip(u.episode), u.reason))
        .collect();
    use What::{Favorite, Watch};
    assert_eq!(
        got,
        [
            (Watch, "Elsewhere", Some((1, 1)), "not_here"),
            (Watch, "Home Videos", Some((1, 1)), "no_provider_id"),
            (Watch, "Renumbered", Some((1, 3)), "numbering"),
            (Watch, "Severance", Some((9, 9)), "episode_not_here"),
            // Both are here under the same title and year.
            (Watch, "Same Name", None, "no_provider_id"),
            (Watch, "Twin", None, "not_here"),
            (Favorite, "Severance", Some((1, 1)), "not_a_watchlist_kind"),
            (Favorite, "Severance", None, "not_a_watchlist_kind"),
            (Favorite, "Home Videos", None, "no_provider_id"),
        ]
    );
}

#[tokio::test]
async fn favourites_become_watchlist_rows_with_the_watchlists_own_ids() {
    let mut h = here().await;
    let m = match_items(&mut h.conn, &h.library, &listed())
        .await
        .unwrap();
    let fav = |show, id, title: &str, poster: &str| Favorite {
        show,
        id,
        title: title.into(),
        poster_path: Some(poster.into()),
    };
    // A movie by its TMDB id, a show by its TheTVDB id.
    assert_eq!(
        m.favorites,
        [
            fav(true, 371980, "Severance", "/sev.jpg"),
            fav(false, 949, "Heat", "/heat.jpg"),
        ]
    );

    sqlx::query("UPDATE shows SET tvdb_id = NULL")
        .execute(&mut *h.conn)
        .await
        .unwrap();
    let m = match_items(&mut h.conn, &h.library, &listed())
        .await
        .unwrap();
    assert_eq!(m.favorites.len(), 1);
    assert!(m.unmatched.iter().any(|u| u.reason == "no_watchlist_id"));
}

#[tokio::test]
async fn something_newer_here_stays() {
    let mut h = here().await;
    sqlx::query(
        "INSERT INTO media_watch_state VALUES (?, 'movie', 4, 5000, 6960, '2026-12-25T00:00:00+00:00', 0)",
    )
    .bind(SUB)
    .execute(&mut *h.conn)
    .await
    .unwrap();
    let m = match_items(&mut h.conn, &h.library, &listed())
        .await
        .unwrap();
    let opts = options(false);
    let sum = apply_watch(&mut h.conn, SUB, &m.history, &h.library.durations, &opts)
        .await
        .unwrap();
    assert_eq!((sum.kept, sum.resume), (1, 0));
    assert!(rows(&mut h).await.iter().any(|r| r.1 == 4 && r.2 == 5000));
}

#[test]
fn nulls_and_missing_fields_are_read_as_unknown() {
    let item: Item = serde_json::from_str(
        r#"{"Id":"1","Type":"Movie","Name":null,"ProviderIds":{"Tmdb":null,"Imdb":"nm1","Tvdb":"x"},
            "UserData":{"LastPlayedDate":null,"Played":null}}"#,
    )
    .unwrap();
    assert!(item.ids().is_empty());
    assert_eq!(when(Some("0001-01-01T00:00:00.0000000Z")), None);
    assert_eq!(
        when(Some("2026-11-02T20:15:30.1234567Z")),
        Some(1_793_650_530)
    );
}
