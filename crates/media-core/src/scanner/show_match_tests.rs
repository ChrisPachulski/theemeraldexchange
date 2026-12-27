use super::*;
use crate::tmdb::stub::StubServer;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../tests/fixtures/tmdb-show-match.json"))
        .expect("show-match fixture parses")
}

/// Percent-decode one query component (`+` is a space).
fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A stub request as `(path without /3, decoded params without api_key)`.
fn request(raw: &str) -> (String, BTreeMap<String, String>) {
    let (path, query) = raw.split_once('?').unwrap_or((raw, ""));
    let path = path.strip_prefix("/3").unwrap_or(path).to_string();
    let params = query
        .split('&')
        .filter(|kv| !kv.is_empty())
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (k != "api_key").then(|| (decode(k), decode(v)))
        })
        .collect();
    (path, params)
}

/// Lowercase alphanumerics, "&" read as "and": how the stub finds the
/// fixture search a query belongs to.
fn loose(s: &str) -> String {
    s.replace('&', " and ")
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// A TMDB stub answering from the fixture: search, details, external ids
/// and find; 404 for anything else (episodes, content ratings).
fn tmdb_stub() -> StubServer {
    let fx = fixture();
    StubServer::start(move |raw| {
        let (path, params) = request(raw);
        let hit = if path == "/search/tv" {
            // "Query|YYYY" answers the year-filtered search when present.
            let query = params.get("query").map_or("", String::as_str);
            let year = params.get("first_air_date_year");
            let find = |want: String| {
                fx["search"]
                    .as_object()
                    .and_then(|m| m.iter().find(|(k, _)| loose(k) == want))
                    .map(|(_, v)| v.clone())
            };
            year.and_then(|y| find(loose(&format!("{query}|{y}"))))
                .or_else(|| find(loose(query)))
        } else if let Some(rest) = path.strip_prefix("/tv/") {
            let parts: Vec<&str> = rest.split('/').collect();
            match parts.as_slice() {
                [id] => fx["details"].get(*id).cloned(),
                [id, "external_ids"] => fx["details"].get(*id).map(|d| d["external_ids"].clone()),
                _ => None,
            }
        } else if let Some(tvdb) = path.strip_prefix("/find/") {
            fx["find"].get(tvdb).cloned()
        } else {
            None
        };
        match hit {
            Some(v) => (200, v.to_string()),
            None => (404, "{}".to_string()),
        }
    })
}

/// Lay out a show folder: `Season N` folders holding one empty video file
/// per listed episode, named `"{file_title} - SxxEyy - Episode.mkv"`, and
/// an optional tvshow.nfo. Returns the folder.
fn show_dir(
    root: &Path,
    folder: &str,
    file_title: &str,
    episodes: &[(i64, i64)],
    nfo: Option<&str>,
) -> PathBuf {
    let dir = root.join(folder);
    for (season, episode) in episodes {
        let season_dir = dir.join(format!("Season {season}"));
        std::fs::create_dir_all(&season_dir).unwrap();
        let name = format!("{file_title} - S{season:02}E{episode:02} - Episode.mkv");
        std::fs::write(season_dir.join(name), b"").unwrap();
    }
    if let Some(text) = nfo {
        std::fs::write(dir.join("tvshow.nfo"), text).unwrap();
    }
    dir
}

fn episode_file(dir: &Path, file_title: &str, season: i64, episode: i64) -> PathBuf {
    dir.join(format!("Season {season}")).join(format!(
        "{file_title} - S{season:02}E{episode:02} - Episode.mkv"
    ))
}

/// A show row matched to `tmdb_id` under `display`'s key (a colliding
/// key gets the `" tmdbN"` suffix, as the scanner does).
async fn seed_show(db: &Db, display: &str, tmdb_id: i64, tvdb_id: Option<i64>) -> i64 {
    let matched = TmdbMatch {
        tmdb_id,
        title: display.into(),
        year: None,
        overview: None,
        poster_path: None,
        imdb_id: None,
        tvdb_id,
        content_rating: Some("TV-Y7".into()),
    };
    upsert_show(db, display, "t", Some(&matched)).await.unwrap()
}

async fn seed_episode_at(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    path: &Path,
    height: i64,
) -> i64 {
    let path = path.to_str().unwrap();
    sqlx::query(
        "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', 'mkv', 1, 'h264', ?, NULL, NULL, '[]', '[]', 't')",
    )
    .bind(path)
    .bind(height)
    .execute(&db.pool)
    .await
    .unwrap();
    let file_id: i64 = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let ep = TmdbEpisode {
        title: Some("from the wrong series".into()),
        air_date: Some("2024-02-22".into()),
    };
    upsert_episode(db, show_id, season, episode, file_id, Some(&ep))
        .await
        .unwrap();
    file_id
}

async fn show_row(db: &Db, id: i64) -> Option<(Option<i64>, Option<i64>, String, Option<i64>)> {
    sqlx::query_as("SELECT tmdb_id, tvdb_id, title, tmdb_match_rule FROM shows WHERE id = ?")
        .bind(id)
        .fetch_optional(&db.pool)
        .await
        .unwrap()
}

/// The 1987 TMNT folder (seasons 1-10) on the household library, as the
/// episode counts of TMDB 160 have them.
const TMNT_1987: &[(i64, i64)] = &[
    (1, 5),
    (2, 13),
    (3, 47),
    (4, 39),
    (5, 22),
    (6, 16),
    (7, 27),
    (8, 8),
    (9, 8),
    (10, 8),
];

fn one_piece_anime() -> Vec<(i64, i64)> {
    let mut eps: Vec<(i64, i64)> = (1..=23).map(|s| (s, 1)).collect();
    eps.push((19, 29));
    eps
}

fn client(stub: &StubServer) -> TmdbClient {
    TmdbClient::with_base(Some("k".into()), stub.base.clone())
}

// TMNT: the search ties 51817 (2012, most popular), 160 (1987), 2284
// (2003), Rise (2018) and Tales (2024) at a full title score. Only 160 has
// a season 10; without the folder the tie went to the 2012 reboot.
#[tokio::test]
async fn tmnt_1987_folder_matches_160_not_the_more_popular_2012_reboot() {
    let root = tempdir().unwrap();
    let dir = show_dir(
        root.path(),
        "Teenage Mutant Ninja Turtles",
        "Teenage Mutant Ninja Turtles",
        TMNT_1987,
        None,
    );
    let stub = tmdb_stub();
    let tmdb = client(&stub);

    let blind = tmdb
        .match_show("Teenage Mutant Ninja Turtles", None)
        .await
        .unwrap();
    assert_eq!(
        blind.tmdb_id, 51817,
        "the evidence-free tie goes to TMDB's order"
    );

    let file = episode_file(&dir, "Teenage Mutant Ninja Turtles", 1, 5);
    let m = tmdb
        .match_show_at("Teenage Mutant Ninja Turtles", &file, None, &[])
        .await
        .unwrap();
    assert_eq!((m.tmdb_id, m.tvdb_id), (160, Some(74582)));
    assert_eq!(m.year, Some(1987));

    // Every later file of the show in the same scan is free.
    let before = stub.total_hits();
    let again = tmdb
        .match_show_at(
            "Teenage Mutant Ninja Turtles",
            &episode_file(&dir, "Teenage Mutant Ninja Turtles", 10, 8),
            None,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(again.tmdb_id, 160);
    assert_eq!(stub.total_hits(), before);
}

#[tokio::test]
async fn folder_median_runtime_counts_regular_episodes_of_the_one_folder() {
    let db = Db::connect_memory().await.unwrap();
    let add = |path: &'static str, secs: Option<i64>| {
        let db = db.clone();
        async move {
            sqlx::query(
                "INSERT INTO media_files (path, size_bytes, mtime, duration_secs, \
                     audio_tracks_json, subtitle_tracks_json, scanned_at) \
                     VALUES (?, 1, 't', ?, '[]', '[]', 't')",
            )
            .bind(path)
            .bind(secs)
            .execute(&db.pool)
            .await
            .unwrap();
        }
    };
    add("/tv/Show/Season 1/Show - S01E01.mkv", Some(1320)).await;
    add("/tv/Show/Season 1/Show - S01E02.mkv", Some(1300)).await;
    let file = Path::new("/tv/Show/Season 1/Show - S01E01.mkv");
    // Two files are not a median yet.
    assert_eq!(folder_median_runtime(&db, file).await.unwrap(), None);
    add("/tv/Show/Season 2/Show - S02E01.mkv", Some(1310)).await;
    assert_eq!(folder_median_runtime(&db, file).await.unwrap(), Some(1310));
    // Specials, extras, unprobed files and the neighbouring "Show 2"
    // and "Show (2024)" folders do not move it.
    add("/tv/Show/Specials/Show - S00E01.mkv", Some(5400)).await;
    add("/tv/Show/Season 0/Show - S00E02.mkv", Some(5400)).await;
    add("/tv/Show/Featurettes/Making Of.mkv", Some(5400)).await;
    add("/tv/Show/Season 2/Show - S02E02.mkv", None).await;
    add("/tv/Show 2/Season 1/Show 2 - S01E01.mkv", Some(5400)).await;
    add("/tv/Show (2024)/Season 1/Show - S01E01.mkv", Some(5400)).await;
    assert_eq!(folder_median_runtime(&db, file).await.unwrap(), Some(1310));
}

// One Piece: the anime row (37854) and a live-action row (111110) both
// hold files from the anime folder (seasons 1-23); the live action has 3
// seasons. The pass folds the live-action row into the anime one.
#[tokio::test]
async fn one_piece_rows_split_across_anime_and_live_action_fold_into_the_anime() {
    let root = tempdir().unwrap();
    let dir = show_dir(
        root.path(),
        "One Piece",
        "One Piece",
        &one_piece_anime(),
        None,
    );
    let db = Db::connect_memory().await.unwrap();
    let anime = seed_show(&db, "One Piece", 37854, Some(81797)).await;
    let live = seed_show(&db, "One Piece", 111110, Some(392276)).await;
    assert_ne!(anime, live);
    let a1 = seed_episode_at(
        &db,
        anime,
        1,
        1,
        &episode_file(&dir, "One Piece", 1, 1),
        1080,
    )
    .await;
    seed_episode_at(
        &db,
        live,
        19,
        29,
        &episode_file(&dir, "One Piece", 19, 29),
        1080,
    )
    .await;
    // A lower-resolution second copy of S01E01 on the live-action row,
    // with watch progress the anime row's episode does not have.
    let extra = dir.join("Season 1").join("One Piece - S01E01 - 720p.mkv");
    std::fs::write(&extra, b"").unwrap();
    seed_episode_at(&db, live, 1, 1, &extra, 720).await;
    let live_s1: i64 =
        sqlx::query_scalar("SELECT id FROM episodes WHERE show_id = ? AND season = 1")
            .bind(live)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
             VALUES ('u', 'episode', ?, 600, 1400, 't', 0)",
        )
        .bind(live_s1)
        .execute(&db.pool)
        .await
        .unwrap();

    let stub = tmdb_stub();
    let tmdb = client(&stub);
    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(
        (
            report.checked,
            report.rematched,
            report.merged,
            report.transient
        ),
        (2, 1, 1, 0)
    );
    assert_eq!(
        show_row(&db, live).await,
        None,
        "the live-action row is gone"
    );
    let (tmdb_id, _, _, rule) = show_row(&db, anime).await.unwrap();
    assert_eq!((tmdb_id, rule), (Some(37854), Some(SHOW_MATCH_RULE)));
    let eps: Vec<(i64, i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT season, episode, file_id, title FROM episodes WHERE show_id = ? ORDER BY season",
    )
    .bind(anime)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(eps.len(), 2);
    assert_eq!((eps[0].0, eps[0].2), (1, a1), "the 1080p copy keeps S01E01");
    // S19E29 moved over untitled (the stub has no episode data: 404,
    // negcached) instead of keeping the live action's title.
    assert_eq!((eps[1].0, eps[1].1, eps[1].3.clone()), (19, 29, None));
    let anime_s1: i64 =
        sqlx::query_scalar("SELECT id FROM episodes WHERE show_id = ? AND season = 1")
            .bind(anime)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let progress: Vec<i64> = sqlx::query_scalar("SELECT media_id FROM media_watch_state")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        progress,
        vec![anime_s1],
        "watch progress follows the episode"
    );

    // Steady state: nothing left to check, zero TMDB requests.
    let before = stub.total_hits();
    tmdb.begin_scan();
    assert_eq!(
        reconcile_show_matches(&db, &tmdb).await.unwrap(),
        MatchReconcileReport::default()
    );
    assert_eq!(stub.total_hits(), before);
}

// Avatar (matched 82452, the 2024 live action: seasons of 8 and 7) and
// Thomas (matched 242531, a 2022 entry with one 4-episode season) move to
// the series their folders hold: 246 and 2304.
#[tokio::test]
async fn avatar_and_thomas_rows_rebind_to_the_series_on_disk() {
    let root = tempdir().unwrap();
    let avatar_dir = show_dir(
        root.path(),
        "Avatar - The Last Airbender",
        "Avatar.The.Last.Airbender",
        &[(1, 1), (1, 20), (2, 20), (3, 21)],
        Some("<tvshow><tmdbid>246</tmdbid><tvdbid>74852</tvdbid></tvshow>"),
    );
    let thomas_eps: Vec<(i64, i64)> = (1..=17).map(|s| (s, 20)).collect();
    let thomas_dir = show_dir(
        root.path(),
        "Thomas the Tank Engine & Friends",
        "Thomas the Tank Engine & Friends",
        &thomas_eps,
        // Jellyfin's own (wrong) match; no TVDB id, and its TMDB id is
        // never read.
        Some("<tvshow><tmdbid>242531</tmdbid></tvshow>"),
    );
    let db = Db::connect_memory().await.unwrap();
    let avatar = seed_show(&db, "Avatar The Last Airbender", 82452, Some(385925)).await;
    let thomas = seed_show(&db, "Thomas the Tank Engine & Friends", 242531, None).await;
    for (s, e) in [(1, 1), (1, 20), (3, 21)] {
        seed_episode_at(
            &db,
            avatar,
            s,
            e,
            &episode_file(&avatar_dir, "Avatar.The.Last.Airbender", s, e),
            1080,
        )
        .await;
    }
    seed_episode_at(
        &db,
        thomas,
        1,
        20,
        &episode_file(&thomas_dir, "Thomas the Tank Engine & Friends", 1, 20),
        1080,
    )
    .await;
    sqlx::query("UPDATE shows SET tmdb_split_key = '82452:3' WHERE id = ?")
        .bind(avatar)
        .execute(&db.pool)
        .await
        .unwrap();

    let stub = tmdb_stub();
    let tmdb = client(&stub);
    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!((report.checked, report.rematched, report.merged), (2, 2, 0));

    let (tmdb_id, tvdb_id, title, rule) = show_row(&db, avatar).await.unwrap();
    assert_eq!((tmdb_id, tvdb_id), (Some(246), Some(74852)));
    assert_eq!(title, "Avatar: The Last Airbender");
    assert_eq!(rule, Some(SHOW_MATCH_RULE));
    let (tmdb_id, tvdb_id, title, _) = show_row(&db, thomas).await.unwrap();
    assert_eq!((tmdb_id, tvdb_id), (Some(2304), Some(78949)));
    assert_eq!(title, "Thomas & Friends");

    // The wrong series' episode data is gone (the stub serves no episodes:
    // each lookup is a definitive miss and negcached), the split chain is
    // left for the split pass to re-decide on the new match.
    let left: Vec<(Option<String>, i64)> =
        sqlx::query_as("SELECT title, tmdb_lookup_attempts FROM episodes WHERE show_id = ?")
            .bind(avatar)
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(left, vec![(None, 1); 3]);
    let (key, chain) = sqlx::query_as::<_, (Option<String>, Option<String>)>(
        "SELECT tmdb_split_key, tmdb_split_chain FROM shows WHERE id = ?",
    )
    .bind(avatar)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!((key, chain), (None, None));
    assert!(stub.hit_count_containing("/tv/246/season/1/episode/20") == 1);
}

// Control: shows already on the right series stay, including the live
// action One Piece in its own "(2023)" folder and both tie-breaks the
// folder cannot decide.
#[tokio::test]
async fn correct_matches_do_not_change() {
    let root = tempdir().unwrap();
    let tmnt_dir = show_dir(
        root.path(),
        "Teenage Mutant Ninja Turtles",
        "Teenage Mutant Ninja Turtles",
        TMNT_1987,
        None,
    );
    let anime_dir = show_dir(
        root.path(),
        "One Piece",
        "One Piece",
        &one_piece_anime(),
        None,
    );
    let live_dir = show_dir(
        root.path(),
        "ONE PIECE (2023)",
        "ONE.PIECE.2023",
        &[(1, 8), (2, 8)],
        Some("<tvshow><tvdbid>392276</tvdbid></tvshow>"),
    );
    let avatar_dir = show_dir(
        root.path(),
        "Avatar - The Last Airbender",
        "Avatar.The.Last.Airbender",
        &[(1, 20), (3, 21)],
        None,
    );
    let db = Db::connect_memory().await.unwrap();
    let rows = [
        (
            seed_show(&db, "Teenage Mutant Ninja Turtles", 160, Some(74582)).await,
            160,
            episode_file(&tmnt_dir, "Teenage Mutant Ninja Turtles", 1, 5),
        ),
        (
            seed_show(&db, "One Piece", 37854, Some(81797)).await,
            37854,
            episode_file(&anime_dir, "One Piece", 1, 1),
        ),
        (
            seed_show(&db, "ONE PIECE 2023", 111110, Some(392276)).await,
            111110,
            episode_file(&live_dir, "ONE.PIECE.2023", 1, 8),
        ),
        (
            seed_show(&db, "Avatar The Last Airbender", 246, Some(74852)).await,
            246,
            episode_file(&avatar_dir, "Avatar.The.Last.Airbender", 1, 20),
        ),
    ];
    for (show, _, file) in &rows {
        let name = file.file_name().unwrap().to_str().unwrap();
        let ParsedName::Episode {
            season, episode, ..
        } = filename::parse_filename(name)
        else {
            panic!("{name} parses as an episode");
        };
        seed_episode_at(&db, *show, season, episode, file, 1080).await;
    }
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(
        (report.checked, report.rematched, report.transient),
        (4, 0, 0)
    );
    for (show, tmdb_id, _) in &rows {
        let (got, _, _, rule) = show_row(&db, *show).await.unwrap();
        assert_eq!((got, rule), (Some(*tmdb_id), Some(SHOW_MATCH_RULE)));
    }
    // Checking never re-fetches episodes or enriches.
    assert_eq!(stub.hit_count_containing("/season/"), 0);
    assert_eq!(stub.hit_count_containing("/external_ids"), 0);

    // A new file in the live-action folder matches the live action.
    tmdb.begin_scan();
    let m = tmdb
        .match_show_at(
            "ONE PIECE 2023",
            &episode_file(&live_dir, "ONE.PIECE.2023", 2, 8),
            None,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(m.tmdb_id, 111110);
}

// A tie the folder cannot decide (one season of 8 local episodes: both
// Avatars have it) keeps the stored match whichever way TMDB's popularity
// order swings; with nothing stored, TMDB's order decides as before.
#[tokio::test]
async fn an_undecidable_tie_keeps_the_stored_match() {
    let root = tempdir().unwrap();
    let eps: Vec<(i64, i64)> = (1..=8).map(|e| (1, e)).collect();
    let dir = show_dir(
        root.path(),
        "Avatar The Last Airbender",
        "Avatar The Last Airbender",
        &eps,
        None,
    );
    let file = episode_file(&dir, "Avatar The Last Airbender", 1, 1);
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    let stored = tmdb
        .match_show_at("Avatar The Last Airbender", &file, Some(82452), &[])
        .await;
    assert_eq!(stored.map(|m| m.tmdb_id), Some(82452));
    let fresh = tmdb
        .match_show_at("Avatar The Last Airbender", &file, None, &[])
        .await;
    assert_eq!(fresh.map(|m| m.tmdb_id), Some(246));
}

/// Episodes 1..=n of each listed season.
fn seasons_of(counts: &[i64]) -> Vec<(i64, i64)> {
    counts
        .iter()
        .zip(1..)
        .flat_map(|(n, s)| (1..=*n).map(move |e| (s, e)))
        .collect()
}

// Controls from the library replay, each a shape a cruder rule got wrong:
// "Friends" ties "Among Friends" (23 seasons) by word subset; Bake Off's
// tvshow.nfo carries An Extra Slice's TVDB id (Jellyfin's mismatch) and
// no entry covers its 17 series; Dragon Ball Super is one 131-episode
// TMDB season against TVDB seasons 1-5, while "Super Dragon Ball Heroes"
// has 6. All keep their match; the Beerus row holding Dragon Ball Super
// season 5 files folds into the Dragon Ball Super row.
#[tokio::test]
async fn spin_offs_wrong_nfo_and_one_season_anime_keep_their_match() {
    let root = tempdir().unwrap();
    let friends = show_dir(
        root.path(),
        "Friends",
        "Friends",
        &seasons_of(&[23, 24, 25, 24, 24, 25, 24, 24, 23, 17]),
        Some("<tvshow><tvdbid>79168</tvdbid></tvshow>"),
    );
    let bake = show_dir(
        root.path(),
        "The Great British Bake Off",
        "The Great British Bake Off",
        &seasons_of(&[
            6, 8, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10,
        ]),
        Some("<tvshow><tvdbid>284546</tvdbid></tvshow>"),
    );
    let dbs = show_dir(
        root.path(),
        "Dragon Ball Super",
        "Dragon Ball Super",
        &seasons_of(&[14, 13, 19, 30, 55]),
        None,
    );
    let db = Db::connect_memory().await.unwrap();
    let friends_row = seed_show(&db, "Friends", 1668, Some(79168)).await;
    let bake_row = seed_show(&db, "The Great British Bake Off", 87012, None).await;
    let dbs_row = seed_show(&db, "Dragon Ball Super", 62715, Some(295068)).await;
    let beerus_row = seed_show(&db, "Dragon Ball Super Beerus", 312359, Some(473154)).await;
    seed_episode_at(
        &db,
        friends_row,
        1,
        1,
        &episode_file(&friends, "Friends", 1, 1),
        1080,
    )
    .await;
    seed_episode_at(
        &db,
        bake_row,
        1,
        1,
        &episode_file(&bake, "The Great British Bake Off", 1, 1),
        1080,
    )
    .await;
    seed_episode_at(
        &db,
        dbs_row,
        1,
        1,
        &episode_file(&dbs, "Dragon Ball Super", 1, 1),
        1080,
    )
    .await;
    seed_episode_at(
        &db,
        beerus_row,
        5,
        1,
        &episode_file(&dbs, "Dragon Ball Super", 5, 1),
        1080,
    )
    .await;

    let stub = tmdb_stub();
    let tmdb = client(&stub);
    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(
        (report.rematched, report.merged, report.transient),
        (1, 1, 0)
    );
    assert_eq!(show_row(&db, friends_row).await.unwrap().0, Some(1668));
    assert_eq!(show_row(&db, bake_row).await.unwrap().0, Some(87012));
    assert_eq!(show_row(&db, dbs_row).await.unwrap().0, Some(62715));
    assert_eq!(show_row(&db, beerus_row).await, None);
    let s5: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM episodes WHERE show_id = ? AND season = 5")
            .bind(dbs_row)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(s5, 1);
}

// A folder is one show: 19 "Digimon Adventure S01Exx" BDRips sit in the
// 1999 "Digimon - Digital Monsters" folder (Sonarr imported them as its
// season 1). Their own search never ties the 1999 entry (31654); the row
// holding the rest of the folder brings it in, and the 2020 reboot
// (98034, 67 episodes) cannot hold the folder's 104.
#[tokio::test]
async fn files_of_one_folder_matched_to_a_reboot_join_the_folder_series() {
    let root = tempdir().unwrap();
    let dir = show_dir(
        root.path(),
        "Digimon - Digital Monsters",
        "Digimon - Digital Monsters",
        &seasons_of(&[54, 50]),
        None,
    );
    let bdrip = dir
        .join("Season 1")
        .join("Digimon Adventure S01E01 (BDRip 1080p Dual Audio) Eng Dub.mkv");
    std::fs::write(&bdrip, b"").unwrap();
    let db = Db::connect_memory().await.unwrap();
    let dub = seed_show(&db, "Digimon Digital Monsters", 31654, None).await;
    let reboot = seed_show(&db, "Digimon Adventure", 98034, Some(376003)).await;
    seed_episode_at(
        &db,
        dub,
        1,
        3,
        &episode_file(&dir, "Digimon - Digital Monsters", 1, 3),
        720,
    )
    .await;
    seed_episode_at(&db, reboot, 1, 1, &bdrip, 1080).await;
    // The reboot's title and still pin for the slot: the 7DS case, a
    // merged row showing the wrong series' episode.
    sqlx::query("UPDATE episodes SET title = 'Reboot Title', tmdb_episode = 4 WHERE show_id = ?")
        .bind(reboot)
        .execute(&db.pool)
        .await
        .unwrap();

    // A new BDRip file in the folder, before the pass runs: no row is
    // stored under its name, so the folder's series decides.
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    let siblings = folder_show_ids(&db, &dir, Some(reboot)).await.unwrap();
    assert_eq!(siblings, vec![31654]);
    let m = tmdb
        .match_show_at("Digimon Adventure", &bdrip, None, &siblings)
        .await
        .unwrap();
    assert_eq!(m.tmdb_id, 31654);

    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!((report.rematched, report.merged), (1, 1));
    assert_eq!(show_row(&db, reboot).await, None);
    let eps: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episodes WHERE show_id = ?")
        .bind(dub)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(eps, 2);
    let moved: (Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT title, tmdb_episode FROM episodes WHERE show_id = ? AND season = 1 AND episode = 1",
    )
    .bind(dub)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_ne!(
        moved.0.as_deref(),
        Some("Reboot Title"),
        "the old series' title goes"
    );
    assert_eq!(moved.1, None, "and its still pin");
}

/// The "Lost in Space (2018)" folder as it is on disk: Sonarr-named
/// seasons 1-2, scene-named season 3.
fn lost_in_space_files(root: &Path) -> Vec<(i64, i64, PathBuf)> {
    let dir = root.join("Lost in Space (2018)");
    let mut files = Vec::new();
    for season in 1..=3_i64 {
        let season_dir = dir.join(format!("Season {season}"));
        std::fs::create_dir_all(&season_dir).unwrap();
        let count = if season == 3 { 8 } else { 10 };
        for episode in 1..=count {
            let name = if season == 3 {
                format!("Lost.In.Space.S03E{episode:02}.Title.EAC3.5.1.1080p.WEBRip.x265-iVy.mkv")
            } else {
                format!("Lost in Space (2018) - S{season:02}E{episode:02} - Title WEBRip-2160p.mkv")
            };
            let path = season_dir.join(name);
            std::fs::write(&path, b"").unwrap();
            files.push((season, episode, path));
        }
    }
    files
}

async fn file_owners(db: &Db) -> Vec<(i64, i64)> {
    sqlx::query_as("SELECT file_id, COUNT(*) FROM episodes GROUP BY file_id HAVING COUNT(*) > 1")
        .fetch_all(&db.pool)
        .await
        .unwrap()
}

// Production after the 1383554 deploy: show 399 matched the 1965 series
// (3051), checked under rule 1, holding all 28 files; show 803, the
// unmatched "Lost in Space (2018" row, still holding seasons 1-2 for the
// same files. The rule-2 pass folds 803 into 399 and moves 399 to the
// 2018 series (75758), with no file listed twice.
#[tokio::test]
async fn lost_in_space_2018_leaves_the_1965_series_and_its_stale_copy_folds() {
    let root = tempdir().unwrap();
    let files = lost_in_space_files(root.path());
    let db = Db::connect_memory().await.unwrap();
    let matched = seed_show(&db, "Lost in Space", 3051, Some(72923)).await;
    let stale = upsert_show(&db, "Lost in Space (2018", "t", None)
        .await
        .unwrap();
    sqlx::query("UPDATE shows SET tmdb_match_rule = 1 WHERE id = ?")
        .bind(matched)
        .execute(&db.pool)
        .await
        .unwrap();
    for (season, episode, path) in &files {
        let file_id = seed_episode_at(&db, matched, *season, *episode, path, 2160).await;
        if *season < 3 {
            upsert_episode(&db, stale, *season, *episode, file_id, None)
                .await
                .unwrap();
        }
    }
    assert_eq!(file_owners(&db).await.len(), 20, "the production state");

    let stub = tmdb_stub();
    let tmdb = client(&stub);
    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(
        (report.folded, report.rematched, report.transient),
        (1, 1, 0)
    );
    assert_eq!(show_row(&db, stale).await, None);
    let (tmdb_id, tvdb_id, _, rule) = show_row(&db, matched).await.unwrap();
    assert_eq!(
        (tmdb_id, tvdb_id, rule),
        (Some(75758), Some(343253), Some(SHOW_MATCH_RULE))
    );
    assert_eq!(file_owners(&db).await, vec![]);
    let eps: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episodes WHERE show_id = ?")
        .bind(matched)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(eps, 28);
}

// The deploy ordering that produced that state: the scan's backfill of
// the unchanged season 1-2 files runs before the pass. Before the fix it
// parsed "Lost in Space (2018", found nothing, took the folder's other
// row (the 1965 match) as the only candidate and bound the files to it,
// so the pass then searched by those files and found nothing either.
// Now the backfill searches "Lost in Space" for 2018 and every row ends
// on the 2018 series.
#[tokio::test]
async fn lost_in_space_scan_from_the_pre_deploy_state_ends_on_the_2018_series() {
    let root = tempdir().unwrap();
    let files = lost_in_space_files(root.path());
    let db = Db::connect_memory().await.unwrap();
    let matched = seed_show(&db, "Lost in Space", 3051, Some(72923)).await;
    let stale = upsert_show(&db, "Lost in Space (2018", "t", None)
        .await
        .unwrap();
    for (season, episode, path) in &files {
        let owner = if *season == 3 { matched } else { stale };
        seed_episode_at(&db, owner, *season, *episode, path, 2160).await;
    }
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    tmdb.begin_scan();
    for (_, _, path) in &files {
        let name = path.file_name().unwrap().to_str().unwrap();
        let parsed = filename::classify(filename::RootKind::Shows, path, name);
        backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
            .await
            .unwrap();
    }
    reconcile_show_matches(&db, &tmdb).await.unwrap();
    let rows: Vec<(i64, Option<i64>, i64)> = sqlx::query_as(
        "SELECT s.id, s.tmdb_id, COUNT(e.id) FROM shows s \
             LEFT JOIN episodes e ON e.show_id = s.id GROUP BY s.id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "one Lost in Space row: {rows:?}");
    assert_eq!((rows[0].1, rows[0].2), (Some(75758), 28));
    assert_eq!(file_owners(&db).await, vec![]);
}

// Two unmatched copies of one show (Yellowstone (2018 x2, Land of the
// Lustrous x2 on production) fold into the older; an unmatched row that
// shares only part of its files is left alone.
#[tokio::test]
async fn unmatched_copies_fold_into_the_older_and_partial_overlaps_stay() {
    let root = tempdir().unwrap();
    let dir = show_dir(root.path(), "Show", "Show", &[(1, 1), (1, 2)], None);
    let db = Db::connect_memory().await.unwrap();
    let older = upsert_show(&db, "Show A", "t", None).await.unwrap();
    let newer = upsert_show(&db, "Show B", "t", None).await.unwrap();
    let partial = upsert_show(&db, "Show C", "t", None).await.unwrap();
    let f1 = seed_episode_at(&db, older, 1, 1, &episode_file(&dir, "Show", 1, 1), 1080).await;
    upsert_episode(&db, newer, 1, 1, f1, None).await.unwrap();
    let f2 = seed_episode_at(&db, partial, 1, 2, &episode_file(&dir, "Show", 1, 2), 1080).await;
    upsert_episode(&db, older, 1, 2, f2, None).await.unwrap();
    let own = dir.join("Season 1").join("Show - S01E03 - Own.mkv");
    std::fs::write(&own, b"").unwrap();
    seed_episode_at(&db, partial, 1, 3, &own, 1080).await;

    assert_eq!(fold_stale_show_rows(&db).await.unwrap(), 1);
    assert!(show_row(&db, newer).await.is_none());
    assert!(show_row(&db, older).await.is_some());
    assert!(show_row(&db, partial).await.is_some());
    assert_eq!(fold_stale_show_rows(&db).await.unwrap(), 0);
}

// What kept 3051 on production: a search that finds nothing left the
// folder's other match (the 1965 series) as the only candidate, and a lone
// candidate won by default. An entry the search did not return must now
// fit the folder on its own: wrong era here, so no match at all.
#[tokio::test]
async fn a_lone_sibling_match_the_folder_rules_out_is_not_taken() {
    let root = tempdir().unwrap();
    let files = lost_in_space_files(root.path());
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let (_, _, file) = &files[0];
    assert!(
        tmdb.match_show_at("LIS", file, None, &[3051])
            .await
            .is_none()
    );
    // Era fits but the series is far too small for the folder's 28 files.
    let small = root.path().join("Battlestar Galactica (2004)");
    let season = small.join("Season 1");
    std::fs::create_dir_all(&season).unwrap();
    for e in 1..=10 {
        std::fs::write(season.join(format!("BSG - S01E{e:02} - x.mkv")), b"").unwrap();
    }
    let file = season.join("BSG - S01E01 - x.mkv");
    assert!(
        tmdb.match_show_at("BSG", &file, None, &[71365])
            .await
            .is_none()
    );
    assert_eq!(
        tmdb.match_show_at("BSG", &file, None, &[1972])
            .await
            .map(|m| m.tmdb_id),
        Some(1972)
    );
}

// "Adventure.Time.2008-S10E04" files (Season 10 of the 278-episode
// folder) searched "Adventure Time" for 2008; TMDB dates the series 2010,
// so the year guard left only undated spin-offs, and the ten-episode
// "Bubblegum & Marceline" (326337) got a row of its own on production.
// When nothing the search tied can hold the folder, the year-less search
// and the stored match are weighed by the folder instead.
#[tokio::test]
async fn a_title_year_tvdb_dates_two_years_early_does_not_pick_a_spin_off() {
    let root = tempdir().unwrap();
    let mut episodes = Vec::new();
    for season in 1..=10 {
        episodes.extend((1..=26).map(|e| (season, e)));
    }
    let dir = show_dir(
        root.path(),
        "Adventure Time",
        "Adventure Time",
        &episodes,
        None,
    );
    let season = dir.join("Season 10");
    let file =
        season.join("Adventure.Time.2008-S10E04-Bonnibel.Bubblegum.1080p.BluRay.x265.ImE.mkv");
    std::fs::write(&file, b"").unwrap();
    let name = file.file_name().unwrap().to_str().unwrap();
    let ParsedName::Episode { show, .. } =
        filename::classify(filename::RootKind::Shows, &file, name)
    else {
        panic!("not an episode");
    };
    assert_eq!(show, "Adventure Time 2008");
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    tmdb.begin_scan();
    for stored in [None, Some(15260)] {
        let m = tmdb.match_show_at(&show, &file, stored, &[]).await.unwrap();
        assert_eq!(m.tmdb_id, 15260, "stored {stored:?}");
    }
}

// "[Sokudo] Land of the Lustrous - S01E01" parsed as "Sokudo] Land of
// the Lustrous", which nothing matches, so two unmatched rows held the
// folder. Parsed right, the backfill matches 74091; TMDB answering no
// episode must not leave the new row empty beside the unmatched ones.
#[tokio::test]
async fn a_group_tagged_unmatched_show_moves_to_its_match_in_one_scan() {
    let root = tempdir().unwrap();
    let dir = root.path().join("Land of the Lustrous").join("Season 1");
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let first = upsert_show(&db, "Sokudo] Land of the Lustrous", "t", None)
        .await
        .unwrap();
    let second = upsert_show(&db, "Sokudo Land of the Lustrous", "t", None)
        .await
        .unwrap();
    let mut files = Vec::new();
    for e in 1..=12 {
        let path = dir.join(format!(
            "[Sokudo] Land of the Lustrous - S01E{e:02} [1080p BD][AV1][dual audio].mkv"
        ));
        std::fs::write(&path, b"").unwrap();
        let file_id = seed_episode_at(&db, first, 1, e, &path, 1080).await;
        if e == 1 {
            upsert_episode(&db, second, 1, 1, file_id, None)
                .await
                .unwrap();
        }
        files.push(path);
    }
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    tmdb.begin_scan();
    for path in &files {
        let name = path.file_name().unwrap().to_str().unwrap();
        let parsed = filename::classify(filename::RootKind::Shows, path, name);
        backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
            .await
            .unwrap();
    }
    reconcile_show_matches(&db, &tmdb).await.unwrap();
    let rows: Vec<(Option<i64>, i64)> = sqlx::query_as(
        "SELECT s.tmdb_id, COUNT(e.id) FROM shows s \
             LEFT JOIN episodes e ON e.show_id = s.id GROUP BY s.id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![(Some(74091), 12)]);
    assert_eq!(file_owners(&db).await, vec![]);
}

// A matched, rated row takes the backfill's fast path, which never moved
// a file off the stale group-tagged row ("[Yameii] Attack on Titan"
// beside "Attack on Titan", live 2026-11-28). The file moves to the slot
// it parses to, even with TMDB answering no episode.
#[tokio::test]
async fn a_stale_row_gives_its_file_to_the_rated_match() {
    let root = tempdir().unwrap();
    let dir = root.path().join("Land of the Lustrous").join("Season 1");
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let matched = seed_show(&db, "Land of the Lustrous", 74091, None).await;
    let kept = dir.join("Land of the Lustrous - S01E01 - Shine.mkv");
    std::fs::write(&kept, b"").unwrap();
    seed_episode_at(&db, matched, 1, 1, &kept, 1080).await;
    let stale = upsert_show(&db, "Sokudo] Land of the Lustrous", "t", None)
        .await
        .unwrap();
    let path = dir.join("[Sokudo] Land of the Lustrous - S01E12 [1080p BD][AV1][dual audio].mkv");
    std::fs::write(&path, b"").unwrap();
    let file = seed_episode_at(&db, stale, 1, 12, &path, 1080).await;
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let name = path.file_name().unwrap().to_str().unwrap();
    let parsed = filename::classify(filename::RootKind::Shows, &path, name);
    backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
        .await
        .unwrap();
    let owner: Vec<(i64, i64, i64)> =
        sqlx::query_as("SELECT show_id, season, episode FROM episodes WHERE file_id = ?")
            .bind(file)
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(owner, vec![(matched, 1, 12)]);
    reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(
        show_row(&db, stale).await,
        None,
        "the emptied stale row is gone"
    );
}

// "ONE PIECE (2023)" files parse to the key "one piece", the anime's row.
// The fast path looked them up as anime episodes, whose slots the anime
// files hold, so all 16 stayed unbound and the live action had no row
// (live 2026-11-28; Cowboy Bebop (2021) the same). A file no row holds,
// in a folder the keyed row has nothing in, takes the folder-aware match.
#[tokio::test]
async fn a_remake_folder_keyed_to_the_original_row_gets_its_own_row() {
    let root = tempdir().unwrap();
    let anime_dir = show_dir(
        root.path(),
        "One Piece",
        "One Piece",
        &one_piece_anime(),
        None,
    );
    let live_dir = root.path().join("ONE PIECE (2023)").join("Season 1");
    std::fs::create_dir_all(&live_dir).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let anime = seed_show(&db, "One Piece", 37854, Some(81797)).await;
    sqlx::query("UPDATE shows SET title = 'ONE PIECE 2023' WHERE id = ?")
        .bind(anime)
        .execute(&db.pool)
        .await
        .unwrap();
    seed_episode_at(
        &db,
        anime,
        1,
        1,
        &episode_file(&anime_dir, "One Piece", 1, 1),
        1080,
    )
    .await;
    let mut live = Vec::new();
    for (e, title) in [(1, "ROMANCE.DAWN"), (2, "The.Man.in.the.Straw.Hat")] {
        let path = live_dir.join(format!(
            "One.Piece.2023.S01E{e:02}.{title}.2160p.NF.WEB-DL.DDP5.1.Atmos.H.265-FLUX.mkv"
        ));
        std::fs::write(&path, b"").unwrap();
        live.push((seed_unbound_file(&db, &path, 2160).await, path));
    }
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    tmdb.begin_scan();
    for (_, path) in &live {
        let name = path.file_name().unwrap().to_str().unwrap();
        let parsed = filename::classify(filename::RootKind::Shows, path, name);
        assert!(
            backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
                .await
                .unwrap()
        );
    }
    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    let rows: Vec<(Option<i64>, String, i64)> = sqlx::query_as(
        "SELECT s.tmdb_id, s.title, COUNT(e.id) FROM shows s \
             LEFT JOIN episodes e ON e.show_id = s.id GROUP BY s.id ORDER BY s.id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (Some(37854), "One Piece".to_string(), 1),
            (Some(111110), "ONE PIECE".to_string(), 2),
        ]
    );
    assert_eq!(report.retitled, 1, "the anime row takes its TMDB name");
    let norm: String = sqlx::query_scalar("SELECT norm_title FROM shows WHERE id = ?")
        .bind(anime)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(norm, "one piece", "the lookup key stays");
    // The next scan's backfill finds the files held and takes the fast
    // path: no request.
    tmdb.begin_scan();
    let before = stub.total_hits();
    for (_, path) in &live {
        let name = path.file_name().unwrap().to_str().unwrap();
        let parsed = filename::classify(filename::RootKind::Shows, path, name);
        backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
            .await
            .unwrap();
    }
    assert_eq!(stub.total_hits(), before);
}

// Live 2026-11-28: 3,931 unchanged files took the slow path on every
// scan, 78 TMDB searches. Rows keyed under an older normalization
// ("bob's burgers"; files now key "bob s burgers") were found by none of
// their files, names that key elsewhere ("Bobs.Burgers") missed the row
// holding them, and rows TMDB has no rating for ("Um, Actually") were
// re-matched for one. One pass re-keys the stale row; after it a steady
// scan asks TMDB nothing.
#[tokio::test]
async fn a_steady_scan_searches_nothing_for_stale_keys_or_unrated_shows() {
    let root = tempdir().unwrap();
    let bobs = root.path().join("Bob's Burgers").join("Season 1");
    let um = root.path().join("Um, Actually").join("Season 1");
    std::fs::create_dir_all(&bobs).unwrap();
    std::fs::create_dir_all(&um).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let burgers = seed_show(&db, "Bob's Burgers", 32726, None).await;
    let actually = seed_show(&db, "Um, Actually", 126565, None).await;
    sqlx::query(
        "UPDATE shows SET norm_title = 'bob''s burgers', content_rating = 'TV-14', \
             tmdb_match_rule = ? WHERE id = ?",
    )
    .bind(SHOW_MATCH_RULE)
    .bind(burgers)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE shows SET tmdb_match_rule = ? WHERE id = ?")
        .bind(SHOW_MATCH_RULE)
        .bind(actually)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut files = Vec::new();
    for (dir, show, season, episode, name) in [
        (
            &bobs,
            burgers,
            1,
            1,
            "Bob's Burgers - S01E01 - Human Flesh WEBDL-1080p.mkv",
        ),
        (
            &bobs,
            burgers,
            1,
            2,
            "Bobs.Burgers.S01E02.Crawl.Space.720p.mkv",
        ),
        (
            &bobs,
            burgers,
            1,
            3,
            "Bob's Burgers - S01E03 - Sacred Cow WEBDL-1080p.mkv",
        ),
        (&um, actually, 1, 1, "Um, Actually - S01E01 - Pilot.mkv"),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, b"").unwrap();
        seed_episode_at(&db, show, season, episode, &path, 1080).await;
        files.push(path);
    }
    // A second copy of a held slot: no row holds it, so only its key finds
    // the show.
    let copy = bobs.join("Bob's Burgers - S01E01 - Human Flesh DVDRip.avi");
    std::fs::write(&copy, b"").unwrap();
    seed_unbound_file(&db, &copy, 480).await;
    files.push(copy);
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(report.rekeyed, 1);
    let norm: String = sqlx::query_scalar("SELECT norm_title FROM shows WHERE id = ?")
        .bind(burgers)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(norm, filename::normalize_show_name("Bob's Burgers"));
    tmdb.begin_scan();
    let before = stub.total_hits();
    for path in &files {
        let name = path.file_name().unwrap().to_str().unwrap();
        let parsed = filename::classify(filename::RootKind::Shows, path, name);
        backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
            .await
            .unwrap();
    }
    assert_eq!(stub.hits()[before..].to_vec(), Vec::<String>::new());
    let second = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(second.rekeyed, 0, "a re-keyed row stays keyed");
}

// Dragon Ball (live 2026-11-29): TMDB has one season of 153 episodes,
// the library (TVDB) six; 140 rows past season 1 were untitled and no
// "TVDB Order" exists. "Toei's Official Divisions" keeps TMDB's season 1
// as it is and cuts the rest the TVDB way, so it fills those rows.
// Downton Abbey's "Chronological" fits the rows too but re-cuts series
// TMDB has (a documentary opens series 2 here), so it is not used.
#[tokio::test]
async fn another_air_date_group_fills_only_what_tmdbs_own_seasons_lack() {
    let root = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let ball = seed_show(&db, "Dragon Ball", 12609, Some(76666)).await;
    let downton = seed_show(&db, "Downton Abbey", 33907, Some(193131)).await;
    for (show, season, episode) in [
        (ball, 1, 1),
        (ball, 1, 2),
        (ball, 2, 1),
        (downton, 1, 1),
        (downton, 2, 1),
        (downton, 2, 2),
        (downton, 2, 3),
    ] {
        let path = root.path().join(format!("{show}-S{season}E{episode}.mkv"));
        seed_episode_at(&db, show, season, episode, &path, 1080).await;
    }
    // Own-numbering lookups titled what TMDB has; Dragon Ball S02E01 and
    // Downton S02E03 (a Christmas special TMDB files in season 0) missed.
    sqlx::query(
        "UPDATE episodes SET title = NULL WHERE (show_id = ? AND season = 2) \
             OR (show_id = ? AND season = 2 AND episode = 3)",
    )
    .bind(ball)
    .bind(downton)
    .execute(&db.pool)
    .await
    .unwrap();
    let seasons = |sizes: &[i64]| {
        let seasons: Vec<serde_json::Value> = sizes
            .iter()
            .enumerate()
            .map(|(n, count)| serde_json::json!({"season_number": n, "episode_count": count}))
            .collect();
        serde_json::json!({ "name": "x", "seasons": seasons }).to_string()
    };
    let episode = |order: usize, season: i64, number: i64, name: &str| {
        serde_json::json!({"order": order, "season_number": season,
                               "episode_number": number, "name": name})
    };
    let listing = |id: &str, name: &str| {
        serde_json::json!({"results": [{"id": id, "type": 1, "name": name}]}).to_string()
    };
    let toei = serde_json::json!({"groups": [
        {"order": 1, "episodes": [episode(0, 1, 1, "Secret"), episode(1, 1, 2, "Oolong")]},
        {"order": 2, "episodes": [episode(0, 1, 3, "Yamcha")]},
    ]})
    .to_string();
    let chronological = serde_json::json!({"groups": [
        {"order": 1, "episodes": [episode(0, 1, 1, "Episode 1")]},
        {"order": 2, "episodes": [
            episode(0, 0, 3, "Return to Downton Abbey"), episode(1, 2, 1, "Episode 1"),
            episode(2, 2, 2, "Episode 2"),
        ]},
    ]})
    .to_string();
    let (ball_details, downton_details) = (seasons(&[0, 3]), seasons(&[3, 1, 2]));
    let (ball_groups, downton_groups) = (
        listing("toei", "Toei's Official Divisions"),
        listing("chrono", "Chronological"),
    );
    let stub = StubServer::start(move |raw| {
        let (path, _) = request(raw);
        let body = match path.as_str() {
            "/tv/12609" => ball_details.clone(),
            "/tv/12609/episode_groups" => ball_groups.clone(),
            "/tv/episode_group/toei" => toei.clone(),
            "/tv/33907" => downton_details.clone(),
            "/tv/33907/episode_groups" => downton_groups.clone(),
            "/tv/episode_group/chrono" => chronological.clone(),
            _ => return (404, "{}".into()),
        };
        (200, body)
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(
        (report.checked, report.regrouped, report.transient),
        (2, 1, 0)
    );
    let titles = |show: i64| {
        let db = &db;
        async move {
            sqlx::query_as::<_, (i64, i64, Option<String>)>(
                "SELECT season, episode, title FROM episodes WHERE show_id = ? \
                     ORDER BY season, episode",
            )
            .bind(show)
            .fetch_all(&db.pool)
            .await
            .unwrap()
        }
    };
    let name = |s: &str| Some(s.to_string());
    assert_eq!(
        titles(ball).await,
        vec![
            (1, 1, name("Secret")),
            (1, 2, name("Oolong")),
            (2, 1, name("Yamcha"))
        ]
    );
    let wrong = name("from the wrong series");
    assert_eq!(
        titles(downton).await,
        vec![
            (1, 1, wrong.clone()),
            (2, 1, wrong.clone()),
            (2, 2, wrong),
            (2, 3, None)
        ],
        "a group that re-cuts TMDB's series 2 changes nothing"
    );
    let stored: Option<String> =
        sqlx::query_scalar("SELECT tmdb_episode_group FROM shows WHERE id = ?")
            .bind(downton)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(stored, None);
    // Only the season listings the by-name titles read; no episode lookups.
    assert_eq!(stub.hit_count_containing("/episode/"), 0);
}

// American Dad (live 2026-11-29): the iVy copies of S02E03 in "Season 3"
// held the slot and the owner's mark; the SiQ copy in "Season 2" was an
// unbound second copy. Quarantining the iVy file pruned it, the cascade
// took the row and the GC the mark, and the next pass bound the SiQ copy
// to a new row with no mark. A file of another episode is no copy, and a
// row with no copy still goes with its file.
#[tokio::test]
async fn a_pruned_episode_file_hands_its_row_to_the_surviving_copy() {
    let root = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "American Dad!", 1433, None).await;
    let folder = root.path().join("American Dad!");
    let (two, three) = (folder.join("Season 2"), folder.join("Season 3"));
    std::fs::create_dir_all(&two).unwrap();
    std::fs::create_dir_all(&three).unwrap();
    let ivy = three.join("American.Dad!.S02E03.All.About.Steve.1080p.WEBRip.x265-iVy.mkv");
    let lone = three.join("American.Dad!.S02E05.Lone.Wolf.1080p.WEBRip.x265-iVy.mkv");
    let siq = two.join("American.Dad!.S02E03.All.About.Steve.1080p.WEBRip.x265-SiQ.mkv");
    let next = two.join("American.Dad!.S02E04.Con.Heir.1080p.WEBRip.x265-SiQ.mkv");
    seed_episode_at(&db, show, 2, 3, &ivy, 1080).await;
    seed_episode_at(&db, show, 2, 5, &lone, 1080).await;
    let mut copies = Vec::new();
    for path in [&siq, &next] {
        std::fs::write(path, b"x").unwrap();
        let id = sqlx::query(
            "INSERT INTO media_files (path, size_bytes, mtime, video_height, \
                 audio_tracks_json, subtitle_tracks_json, scanned_at) \
                 VALUES (?, 1, 't', 1080, '[]', '[]', 't')",
        )
        .bind(path.to_str().unwrap())
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        copies.push(id);
    }
    let row: i64 = sqlx::query_scalar(
        "SELECT id FROM episodes WHERE show_id = ? AND season = 2 AND episode = 3",
    )
    .bind(show)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at, completed) \
             VALUES ('plex:1', 'episode', ?, 't', 1)",
    )
    .bind(row)
    .execute(&db.pool)
    .await
    .unwrap();

    let removed = prune_missing_files(&db, &[root.path().to_path_buf()])
        .await
        .unwrap();
    gc_orphan_watch_state(&db).await.unwrap();

    assert_eq!(removed, 2);
    let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT id, episode, file_id FROM episodes WHERE show_id = ? ORDER BY episode",
    )
    .bind(show)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![(row, 3, copies[0])], "S02E05 had no copy");
    let kept: Vec<i64> =
        sqlx::query_scalar("SELECT media_id FROM media_watch_state WHERE media_kind = 'episode'")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(kept, vec![row]);
}

// MythBusters (live 2026-11-29): no order TMDB has fits its files. The
// scene rips number the TV order's seasons 1-20 ("S10E01" is TMDB's 9x1,
// "Mission Impossible Mask", by its subtitles), the DVD rips TMDB's own,
// with the title in the name; 35 rows were untitled and most scene rows
// from season 8 on titled from another episode. Reduced: TMDB's own
// seasons hold 3 and 2 episodes; the TV order adds a season 3 and files
// the pilot under its specials group.
#[tokio::test]
async fn a_tv_ordered_show_titles_each_file_by_its_name_else_its_tv_slot() {
    let root = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "MythBusters", 1428, Some(73388)).await;
    for (season, episode, folder, name) in [
        (
            1,
            1,
            "Season 2003",
            "Mythbusters.S01E01.Jet.Assisted.Chevy.DVDRip.mkv",
        ),
        (
            1,
            2,
            "Season 2003",
            "Mythbusters.S01E02.1080p.WEB.h264-EDITH.mkv",
        ),
        (2, 1, "Season 2010", "Mythbusters.S02E01.Chicken.Gun.mkv"),
        (
            3,
            1,
            "Season 2004",
            "Mythbusters.S03E01.1080p.WEB.h264-EDITH.mkv",
        ),
    ] {
        let dir = root.path().join("MythBusters").join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        seed_episode_at(&db, show, season, episode, &dir.join(name), 1080).await;
    }
    let details = serde_json::json!({ "name": "MythBusters", "seasons": [
        {"season_number": 0, "episode_count": 1},
        {"season_number": 1, "episode_count": 3},
        {"season_number": 2, "episode_count": 2},
    ]})
    .to_string();
    let listing = serde_json::json!({"results": [
        {"id": "dvd", "type": 3, "name": "DVD"}, {"id": "tv", "type": 7, "name": "TV"},
    ]})
    .to_string();
    let episode = |order: usize, season: i64, number: i64, name: &str, aired: &str| {
        serde_json::json!({"order": order, "season_number": season, "episode_number": number,
                               "name": name, "air_date": aired})
    };
    let tv = serde_json::json!({"groups": [
        {"order": 1, "episodes": [
            episode(0, 1, 2, "Exploding Toilet", "2003-09-23"),
            episode(1, 1, 3, "Penny Drop", "2003-10-01"),
        ]},
        {"order": 2, "episodes": [episode(0, 2, 1, "Biscuit Bazooka", "2004-01-01")]},
        {"order": 3, "episodes": [episode(0, 2, 2, "Chicken Gun", "2004-02-01")]},
        {"order": 0, "episodes": [episode(0, 1, 1, "Jet Assisted Chevy", "2003-01-23")]},
    ]})
    .to_string();
    let stub = StubServer::start(move |raw| {
        let (path, _) = request(raw);
        let body = match path.as_str() {
            "/tv/1428" => details.clone(),
            "/tv/1428/episode_groups" => listing.clone(),
            "/tv/episode_group/tv" => tv.clone(),
            _ => return (404, "{}".into()),
        };
        (200, body)
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(
        (report.checked, report.regrouped, report.transient),
        (1, 1, 0)
    );
    let titles: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT season, episode, title FROM episodes WHERE show_id = ? ORDER BY season, episode",
    )
    .bind(show)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let name = |s: &str| Some(s.to_string());
    assert_eq!(
        titles,
        vec![
            (1, 1, name("Jet Assisted Chevy")),
            (1, 2, name("Penny Drop")),
            (2, 1, name("Biscuit Bazooka")),
            (3, 1, name("Chicken Gun")),
        ],
        "the pilot by its name, a 2004 title in a 2010 folder by its slot"
    );
    let stored: Option<String> =
        sqlx::query_scalar("SELECT tmdb_episode_group FROM shows WHERE id = ?")
            .bind(show)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(stored.as_deref(), Some("tv:tv"));
    // A later lookup goes the same way, and a file no row holds yet by its own name.
    let ep = |f: TmdbFetch<TmdbEpisode>| match f {
        TmdbFetch::Found(e) => e.title,
        _ => None,
    };
    let at = lookup_episode(&db, &tmdb, (show, 1428), 1, 2, None)
        .await
        .unwrap();
    assert_eq!(ep(at), name("Penny Drop"));
    let new = "MythBusters/Season 2003/Mythbusters.S01E03.Exploding.Toilet.mkv";
    let at = lookup_episode(&db, &tmdb, (show, 1428), 1, 3, Some(new))
        .await
        .unwrap();
    assert_eq!(ep(at), name("Exploding Toilet"));
    assert_eq!(stub.hit_count_containing("/season/"), 0);
    let again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(again.checked, 0);
}

// Dora the Explorer, The Simpsons, Firefly (live 2026-11-29): rows are
// numbered by their files (Sonarr's TVDB order, a DVD order) and were
// titled by TMDB's own episode at that number, which is another
// episode where the orders differ ("The.Simpsons.S03E03.Bart.the.
// Murderer" showed "When Flanders Failed"). A row whose name titles one
// episode of its season takes that one's title and air date; a name
// titling none, or two, keeps what the row has.
#[tokio::test]
async fn a_row_takes_the_title_its_file_name_gives_in_its_season() {
    let root = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "Order Show", 500, None).await;
    let dir = root.path().join("Order Show").join("Season 1");
    std::fs::create_dir_all(&dir).unwrap();
    for (episode, name) in [
        (1, "Order.Show.S01E01.Second.Title.1080p.mkv"),
        (2, "Order.Show.S01E02.First.Title.1080p.mkv"),
        (3, "Order.Show.S01E03.First.Title.and.Second.Title.mkv"),
        (4, "Fourth Title S01E04 1080p.mkv"),
        (5, "Order.Show.S01E05-E06.Third.Title.and.Fourth.Title.mkv"),
    ] {
        seed_episode_at(&db, show, 1, episode, &dir.join(name), 1080).await;
    }
    let details = serde_json::json!({ "name": "Order Show", "seasons": [
        {"season_number": 1, "episode_count": 6},
    ]})
    .to_string();
    let episode = |number: i64, name: &str, aired: &str| {
        serde_json::json!({"season_number": 1, "episode_number": number,
                               "name": name, "air_date": aired})
    };
    let season = serde_json::json!({"episodes": [
        episode(1, "First Title", "2001-01-01"),
        episode(2, "Second Title", "2001-01-08"),
        episode(3, "Third Title", "2001-01-15"),
        episode(4, "Fourth Title", "2001-01-22"),
    ]})
    .to_string();
    let stub = StubServer::start(move |raw| {
        let (path, _) = request(raw);
        let body = match path.as_str() {
            "/tv/500" => details.clone(),
            "/tv/500/season/1" => season.clone(),
            _ => return (404, "{}".into()),
        };
        (200, body)
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!((report.checked, report.named, report.transient), (1, 3, 0));
    let rows: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT episode, title, air_date FROM episodes WHERE show_id = ? ORDER BY episode",
    )
    .bind(show)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let some = |s: &str| Some(s.to_string());
    let seeded = (some("from the wrong series"), some("2024-02-22"));
    assert_eq!(
        rows,
        vec![
            (1, some("Second Title"), some("2001-01-08")),
            (2, some("First Title"), some("2001-01-01")),
            (3, some("First Title / Second Title"), some("2001-01-01")),
            (4, seeded.0.clone(), seeded.1.clone()),
            (5, some("Third Title and Fourth Title"), seeded.1.clone()),
        ],
        "two names title one episode each; one titles two (both, in its order); one only before its marker; a two-episode file matches no episode, its stale title giving way to its name"
    );
    let pinned: Vec<Option<i64>> =
        sqlx::query_scalar("SELECT tmdb_episode FROM episodes WHERE show_id = ? ORDER BY episode")
            .bind(show)
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        pinned,
        vec![Some(2), Some(1), Some(1), None, None],
        "a re-titled row keeps the TMDB episode its still comes from"
    );
    // A later lookup goes the same way; a name titling nothing keeps the slot.
    let title = |f: TmdbFetch<TmdbEpisode>| match f {
        TmdbFetch::Found(e) => e.title,
        _ => None,
    };
    let at = lookup_episode(&db, &tmdb, (show, 500), 1, 1, None)
        .await
        .unwrap();
    assert_eq!(title(at), some("Second Title"));
    assert_eq!(stub.hit_count_containing("/season/1/episode/"), 0);
    let again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(again.checked, 0);
}

// The Simpsons and Family Guy (replay 2026-11-29): a row re-titled by
// name can take the title its neighbour held from the slot, and the
// neighbour's name titles nothing, so two rows showed one title. Season
// 1: the nameless row is the season's only one and one episode is
// claimed by no row, so it takes that one. Season 2: two nameless rows,
// so the one whose slot title is claimed is left untitled, and a later
// slot lookup does not bring the title back.
#[tokio::test]
async fn a_nameless_row_gives_up_a_title_another_row_claims() {
    let root = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "Gap Show", 600, None).await;
    let rows = [
        (1, 1, "Gap.Show.S01E01.Alpha.Run.1080p.mkv", "Alpha Run"),
        (1, 2, "Gap.Show.S01E02.Gamma.Run.1080p.mkv", "Beta Run"),
        (1, 3, "Gap.Show.S01E03.1080p.mkv", "Gamma Run"),
        (2, 1, "Gap.Show.S02E01.Echo.Run.1080p.mkv", "Delta Run"),
        (2, 2, "Gap.Show.S02E02.1080p.mkv", "Echo Run"),
        (2, 3, "Gap.Show.S02E03.1080p.mkv", "Foxtrot Run"),
    ];
    for (season, episode, name, slot_title) in rows {
        let dir = root
            .path()
            .join("Gap Show")
            .join(format!("Season {season}"));
        std::fs::create_dir_all(&dir).unwrap();
        seed_episode_at(&db, show, season, episode, &dir.join(name), 1080).await;
        sqlx::query(
            "UPDATE episodes SET title = ? WHERE show_id = ? AND season = ? AND episode = ?",
        )
        .bind(slot_title)
        .bind(show)
        .bind(season)
        .bind(episode)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let details = serde_json::json!({ "name": "Gap Show", "seasons": [
        {"season_number": 1, "episode_count": 3},
        {"season_number": 2, "episode_count": 3},
    ]})
    .to_string();
    let listing = |season: i64, names: [&str; 3]| {
        let episodes: Vec<_> = (1..=3)
            .zip(names)
            .map(|(n, name)| {
                serde_json::json!({"season_number": season, "episode_number": n,
                                       "name": name, "air_date": format!("2001-0{season}-0{n}")})
            })
            .collect();
        serde_json::json!({ "episodes": episodes }).to_string()
    };
    let one = listing(1, ["Alpha Run", "Beta Run", "Gamma Run"]);
    let two = listing(2, ["Delta Run", "Echo Run", "Foxtrot Run"]);
    let stub = StubServer::start(move |raw| {
        let (path, _) = request(raw);
        let body = match path.as_str() {
            "/tv/600" => details.clone(),
            "/tv/600/season/1" => one.clone(),
            "/tv/600/season/2" => two.clone(),
            _ => return (404, "{}".into()),
        };
        (200, body)
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let titles = || async {
        let rows: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
            "SELECT season, episode, title FROM episodes WHERE show_id = ? \
                 ORDER BY season, episode",
        )
        .bind(show)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        rows
    };
    let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(
        (
            report.named,
            report.filled,
            report.cleared,
            report.transient
        ),
        (3, 1, 1, 0)
    );
    let some = |s: &str| Some(s.to_string());
    let want = vec![
        (1, 1, some("Alpha Run")),
        (1, 2, some("Gamma Run")),
        (1, 3, some("Beta Run")),
        (2, 1, some("Echo Run")),
        (2, 2, None),
        (2, 3, some("Foxtrot Run")),
    ];
    assert_eq!(
        titles().await,
        want,
        "S01E03 takes the spare; S02E02 is left untitled"
    );
    let pinned: Vec<(i64, i64, Option<i64>)> = sqlx::query_as(
        "SELECT season, episode, tmdb_episode FROM episodes WHERE show_id = ? \
             ORDER BY season, episode",
    )
    .bind(show)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        pinned,
        vec![
            (1, 1, Some(1)),
            (1, 2, Some(3)),
            (1, 3, Some(2)),
            (2, 1, Some(2)),
            (2, 2, None),
            (2, 3, None),
        ]
    );
    let at = lookup_episode(&db, &tmdb, (show, 600), 2, 2, None)
        .await
        .unwrap();
    assert!(
        matches!(at, TmdbFetch::DefinitiveMiss),
        "the slot lookup keeps S02E02 untitled"
    );
    refetch_episodes(&db, &tmdb, &[(show, 2, 2)]).await.unwrap();
    assert_eq!(titles().await, want);
    assert_eq!(stub.hit_count_containing("/episode/"), 0);
}

// TNG, The Office and SpongeBob (replay 2026-11-29): a name titling a
// one-word title ("S01E08 - Justice Bluray-1080p") or one segment of a
// TMDB title ("Shell Shocked" of "Shell Shocked / Chum Bucket Supreme")
// titled nothing, and a name holding two titles was titled by one. Now
// a short title that is the whole name, a segment, and both of two
// titles ("A / B", the first for the still) title the row; a pair
// claims both its episodes, so a nameless row holding one gives it up.
// Octonauts (replay): "S04E02.The.Hidden.Lake" is "Octonauts and the
// Hidden Lake", and keeps that whole title.
#[tokio::test]
async fn a_name_titles_a_short_title_a_segment_or_two_episodes() {
    let root = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "Word Show", 700, None).await;
    let dir = root.path().join("Word Show").join("Season 1");
    std::fs::create_dir_all(&dir).unwrap();
    for (episode, name) in [
        (1, "Word Show - S01E01 - Haven Bluray-1080p.mkv"),
        (2, "Word Show - S01E02 - Justice Bluray-1080p.mkv"),
        (3, "Word.Show.S01E03.Shell.Shocked.WEBRip.1080p.mkv"),
        (
            4,
            "Word.Show.S01E04.The.Algaes.Always.Greener.and.Spongeguard.on.Duty.1080p.mkv",
        ),
        (5, "Word.Show.S01E05.Justice.League.1080p.mkv"),
        (6, "Word.Show.S01E06.The.Hidden.Lake.1080p.mkv"),
    ] {
        seed_episode_at(&db, show, 1, episode, &dir.join(name), 1080).await;
    }
    let details = serde_json::json!({ "name": "Word Show", "seasons": [
        {"season_number": 1, "episode_count": 6},
    ]})
    .to_string();
    let names = [
        "Justice",
        "Haven",
        "Shell Shocked / Chum Bucket Supreme",
        "The Algae's Always Greener",
        "SpongeGuard on Duty",
        "Word Show and the Hidden Lake",
    ];
    let episodes: Vec<_> = (1..=6)
        .zip(names)
        .map(|(n, name)| {
            serde_json::json!({"season_number": 1, "episode_number": n,
                                   "name": name, "air_date": format!("2002-01-0{n}")})
        })
        .collect();
    let season = serde_json::json!({ "episodes": episodes }).to_string();
    let stub = StubServer::start(move |raw| {
        let (path, _) = request(raw);
        let body = match path.as_str() {
            "/tv/700" => details.clone(),
            "/tv/700/season/1" => season.clone(),
            _ => return (404, "{}".into()),
        };
        (200, body)
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(
        (
            report.named,
            report.filled,
            report.cleared,
            report.transient
        ),
        (5, 0, 1, 0)
    );
    type Row = (i64, Option<String>, Option<String>, Option<i64>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT episode, title, air_date, tmdb_episode FROM episodes WHERE show_id = ? \
             ORDER BY episode",
    )
    .bind(show)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let some = |s: &str| Some(s.to_string());
    assert_eq!(
        rows,
        vec![
            (1, some("Haven"), some("2002-01-02"), Some(2)),
            (2, some("Justice"), some("2002-01-01"), Some(1)),
            (3, some("Shell Shocked"), some("2002-01-03"), Some(3)),
            (
                4,
                some("The Algae's Always Greener / SpongeGuard on Duty"),
                some("2002-01-04"),
                Some(4)
            ),
            (5, some("Justice League"), None, None),
            (
                6,
                some("Word Show and the Hidden Lake"),
                some("2002-01-06"),
                Some(6)
            ),
        ],
        "a short whole name, a short of a \" / \" title, a pair (claiming S01E05's slot \
             episode, so S01E05 keeps only its name's title), and a part of an \" and \" \
             title, which keeps its whole title"
    );
    let at = lookup_episode(&db, &tmdb, (show, 700), 1, 4, None)
        .await
        .unwrap();
    assert!(
        matches!(&at, TmdbFetch::Found(e)
                if e.title.as_deref() == Some("The Algae's Always Greener / SpongeGuard on Duty")),
        "{at:?}"
    );
}

#[test]
fn a_placeholder_title_names_no_episode() {
    for title in [
        "",
        " ",
        "Episode 3",
        "episode 12",
        "Ep. 4",
        "Week 2",
        "Folge 12",
        "Épisode 5",
        "Chapter 7",
        "Part 2",
        "#5",
        "12",
        "Episode 1.05",
        "TBA",
        "Episode Two",
    ] {
        assert!(placeholder_title(title), "{title:?}");
    }
    for title in [
        "Who Are You",
        "Night Country: Part 1",
        "Episode Two Hundred",
        "The 4th",
    ] {
        assert!(!placeholder_title(title), "{title:?} names an episode");
    }
}

#[test]
fn a_name_carries_the_title_past_its_marker() {
    for (name, want) in [
        (
            "Silo - S03E01 - Who Are You WEBDL-1080p.mkv",
            Some("Who Are You"),
        ),
        (
            "Family Ties - S06E06 - Super Mom DVD.mkv",
            Some("Super Mom"),
        ),
        (
            "The Cosby Show - S05E19 - The Boys of Winter SDTV.mp4",
            Some("The Boys of Winter"),
        ),
        (
            "Shark Tank - S15E03 - Bot-It, Wellingtons, Glove Wrap WEBDL-720p.mkv",
            Some("Bot-It, Wellingtons, Glove Wrap"),
        ),
        (
            "Show - S01E04 - Operation - C.A.M.P. HDTV-720p.mkv",
            Some("Operation - C.A.M.P."),
        ),
        (
            "Dora.the.Explorer.S02E01.The.Big.Storm.576p.mkv",
            Some("The Big Storm"),
        ),
        ("Los Simpson 33x05 En el clavo.mkv", Some("En el clavo")),
        ("Show - S01E05 - Episode 5 WEBDL-1080p.mkv", None),
        ("Show - S01E05 - TBA WEBDL-1080p.mkv", None),
        ("The Seven Deadly Sins S01E09 1080p.mkv", None),
        ("Show.S01E05.INTERNAL.1080p.WEB.X264-INFLATE.mkv", None),
        (
            "[Yameii].Attack.on.Titan-S04E29.[English.Dub].[AS.WEB-DL.1080p].mkv",
            None,
        ),
        ("Show - S01E18-E19 - A + B WEBDL-1080p.mkv", Some("A + B")),
        (
            "Daniel.Tigers.Neighborhood.S08E01-02.Grownups.Music.Shop.1080p.mkv",
            Some("Grownups Music Shop"),
        ),
        (
            "Family.Guy.S11E16.12.and.a.Half.Angry.Men.1080p.mkv",
            Some("12 and a Half Angry Men"),
        ),
        ("Show.S01E05.mkv", None),
        ("Rocket.Power.S04E07.DSR.x264-REGRET.mp4", None),
        (
            "Family.Guy.S08E21.Partial.Terms.of.Endearment.1080p-AMZN.WEB-DL.mkv",
            Some("Partial Terms of Endearment"),
        ),
        ("Mythic.Quest.2x09.TBD.ITA-ENG.1080p.WEB.mkv", None),
        (
            "Downton.Abbey.S01E04.Episode.Four.1080p.AMZN.WEB-DL.mkv",
            None,
        ),
        (
            "Codename.Kids.Next.Door.S03E06.Operation.A.R.C.H.I.V.E.1080p.mkv",
            Some("Operation A.R.C.H.I.V.E."),
        ),
    ] {
        assert_eq!(name_title(Path::new(name)).as_deref(), want, "{name}");
    }
    assert_eq!(
        shown_title(
            Some("Episode 3"),
            Path::new("S - S01E03 - Real WEBDL-1080p.mkv")
        )
        .as_deref(),
        Some("Real")
    );
    assert_eq!(
        shown_title(Some("Kept"), Path::new("S - S01E03 - Real WEBDL-1080p.mkv")).as_deref(),
        Some("Kept"),
        "a real TMDB title stands"
    );
    assert_eq!(
        shown_title(Some("Episode 3"), Path::new("S.S01E03.1080p.mkv")).as_deref(),
        Some("Episode 3"),
        "a name with no title keeps TMDB's placeholder"
    );
}

// Bob the Builder (live 2026-11-29): a split show (TMDB 10938, then 44396
// from season 19) was left out of the by-name pass, so S02E11 "Wendy's
// Tennis Court" kept its slot's title "Pilchard Goes Fishing". Its own
// seasons are re-titled like any show's, its chained ones on the chained
// entry's season, with no TMDB episode pinned there for the stills.
// Bob the Builder S21E01-02 holds two episodes; its name titled it by
// the second, the only title it spells whole.
#[test]
fn a_two_episode_name_titles_neither() {
    let listing: Vec<crate::episode_group::GroupEpisode> =
        ["The A-mazing Maze", "Grand Marshal Bob"]
            .into_iter()
            .zip(1..)
            .map(|(title, n)| crate::episode_group::GroupEpisode {
                season: 3,
                episode: n,
                tmdb_season: 3,
                tmdb_episode: n,
                title: Some(title.to_string()),
                air_date: None,
                still_path: None,
            })
            .collect();
    for name in [
        "Bob.the.Builder-S03E01-02-A-mazing.Maze.+.Grand.Marshal.Bob.WEBRip-720p.mkv",
        "Bob.the.Builder.S03E01-E02.A-mazing.Maze.+.Grand.Marshal.Bob.WEBRip-720p.mkv",
    ] {
        assert!(
            own_titled_episode(&listing, Path::new(name), 3).is_none(),
            "{name}"
        );
    }
    let one = "Bob.the.Builder-S03E02-Grand.Marshal.Bob.WEBRip-720p.mkv";
    assert!(own_titled_episode(&listing, Path::new(one), 3).is_some());
    // Its title, where it needs one, is the whole name past the range.
    for (name, title) in [
        (
            "Bob.the.Builder-S21E01-02-A-mazing.Maze.+.Grand.Marshal.Bob.WEBRip-720p.mkv",
            Some("A-mazing Maze + Grand Marshal Bob"),
        ),
        (
            "SpongeBob SquarePants - S03E21-E22 - Club SpongeBob + My Pretty Seahorse WEBDL-1080p.mkv",
            Some("Club SpongeBob + My Pretty Seahorse"),
        ),
        (
            "TazMania.S03E05E06.Never.Cry.Taz.Bully.for.Bull.480p.TUBI.WEB-DL.mkv",
            Some("Never Cry Taz Bully for Bull"),
        ),
        ("Show.S08E01-02.1080p.WEB.x264-GRP.mkv", None),
        (
            "Dexters.Laboratory.S02E54E55E56.Dont.Be.a.Baby.Dial.M.For.Monkey.720p.mkv",
            Some("Dont Be a Baby Dial M For Monkey"),
        ),
    ] {
        assert_eq!(name_title(Path::new(name)).as_deref(), title, "{name}");
    }
}

#[tokio::test]
async fn a_split_show_is_re_titled_by_name_on_its_chained_seasons() {
    let root = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "Bob", 900, None).await;
    sqlx::query("UPDATE shows SET tmdb_split_chain = ? WHERE id = ?")
        .bind(r#"{"links":[{"tmdb_id":900,"first_season":1},{"tmdb_id":901,"first_season":3}]}"#)
        .bind(show)
        .execute(&db.pool)
        .await
        .unwrap();
    for (season, episode, name, stored) in [
        (
            1,
            1,
            "Bob.S01E01.Travis.Paints.the.Town.1080p.mkv",
            "Scoop Saves the Day",
        ),
        (
            1,
            2,
            "Bob.S01E02.Scoop.Saves.the.Day.1080p.mkv",
            "Travis Paints the Town",
        ),
        (
            3,
            1,
            "Bob.S03E01.Muck.Gets.Stuck.1080p.mkv",
            "Bob's Big Surprise",
        ),
        (
            3,
            2,
            "Bob.S03E02.Bob's.Big.Surprise.1080p.mkv",
            "Muck Gets Stuck",
        ),
    ] {
        let dir = root.path().join("Bob").join(format!("Season {season}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, b"").unwrap();
        seed_episode_at(&db, show, season, episode, &path, 1080).await;
        sqlx::query(
            "UPDATE episodes SET title = ? WHERE show_id = ? AND season = ? AND episode = ?",
        )
        .bind(stored)
        .bind(show)
        .bind(season)
        .bind(episode)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let listing = |names: [&str; 2]| {
        let episodes: Vec<_> = (1..=2)
            .zip(names)
            .map(|(n, name)| {
                serde_json::json!({"season_number": 1, "episode_number": n,
                                       "name": name, "air_date": format!("1999-01-0{n}")})
            })
            .collect();
        serde_json::json!({ "episodes": episodes }).to_string()
    };
    let own = listing(["Scoop Saves the Day", "Travis Paints the Town"]);
    let chained = listing(["Bob's Big Surprise", "Muck Gets Stuck"]);
    let stub = StubServer::start(move |raw| {
        let (path, _) = request(raw);
        match path.as_str() {
            "/tv/900/season/1" => (200, own.clone()),
            "/tv/901/season/1" => (200, chained.clone()),
            _ => (404, "{}".into()),
        }
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!((report.checked, report.transient), (1, 0));
    let rows: Vec<(i64, i64, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT season, episode, title, tmdb_episode FROM episodes \
             WHERE show_id = ? ORDER BY season, episode",
    )
    .bind(show)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let some = |s: &str| Some(s.to_string());
    assert_eq!(
        rows,
        vec![
            (1, 1, some("Travis Paints the Town"), Some(2)),
            (1, 2, some("Scoop Saves the Day"), Some(1)),
            (3, 1, some("Muck Gets Stuck"), None),
            (3, 2, some("Bob's Big Surprise"), None),
        ]
    );
    assert_eq!(
        stub.hit_count_containing("/season/"),
        2,
        "{:?}",
        stub.hits()
    );
    assert_eq!(
        tmdb.cached_seasons(),
        0,
        "the chained entry's listings go too"
    );
    let again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(again.checked, 0);
}

// Shark Tank (live 2026-11-29): TMDB titles 126 of its rows "Episode N";
// Sonarr names their files by TVDB's titles ("Bot-It, Wellingtons, ...").
// Outer Banks S05E01 kept the "Episode 1" it was first stored with after
// TMDB named it "The Crossing": a titled row is never looked up again.
// And a rename (Sonarr's RenameFiles) changes no row count, so the show
// was never re-decided and the new names were never read.
#[tokio::test]
async fn a_placeholder_title_gives_way_and_a_rename_re_decides() {
    let root = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "Tank", 701, None).await;
    let dir = root.path().join("Tank").join("Season 1");
    std::fs::create_dir_all(&dir).unwrap();
    let mut files = Vec::new();
    for (episode, name, stored) in [
        (
            1,
            "Tank - S01E01 - Bot-It, PupBox WEBDL-720p.mkv",
            "Episode 1",
        ),
        (2, "Tank.S01E02.1080p.WEB.x264-GRP.mkv", "Episode 2"),
        (3, "Tank.S01E03.1080p.WEB.x264-GRP.mkv", "Episode 3"),
        (4, "Tank.S01E04.1080p.WEB.x264-GRP.mkv", "Kept Title"),
        (
            5,
            "Tank - S01E05 - Sin of the Forest WEBDL-720p.mkv",
            "THE BOY'S DEPARTURE",
        ),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, b"").unwrap();
        files.push(seed_episode_at(&db, show, 1, episode, &path, 1080).await);
        sqlx::query("UPDATE episodes SET title = ? WHERE show_id = ? AND episode = ?")
            .bind(stored)
            .bind(show)
            .bind(episode)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let details = serde_json::json!({ "name": "Tank", "seasons": [
        {"season_number": 1, "episode_count": 5},
    ]})
    .to_string();
    let names = [
        "Episode 1",
        "The Crossing",
        "Episode 3",
        "Kept Title",
        "The Sin in the Forest",
    ];
    let episodes: Vec<_> = (1..=5)
        .zip(names)
        .map(|(n, name)| {
            serde_json::json!({"season_number": 1, "episode_number": n,
                                   "name": name, "air_date": format!("2014-10-0{n}")})
        })
        .collect();
    let season = serde_json::json!({ "episodes": episodes }).to_string();
    let stub = StubServer::start(move |raw| {
        let (path, _) = request(raw);
        let body = match path.as_str() {
            "/tv/701" => details.clone(),
            "/tv/701/season/1" => season.clone(),
            _ => return (404, "{}".into()),
        };
        (200, body)
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let titles = || async {
        sqlx::query_as::<_, (i64, Option<String>)>(
            "SELECT episode, title FROM episodes WHERE show_id = ? ORDER BY episode",
        )
        .bind(show)
        .fetch_all(&db.pool)
        .await
        .unwrap()
    };
    let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(
        (report.checked, report.refreshed, report.transient),
        (1, 4, 0),
        "rows 1, 2 and 5 re-titled, row 3 takes its slot's air date"
    );
    assert_eq!(
        tmdb.cached_seasons(),
        0,
        "the pass forgets a show's listings"
    );
    let some = |s: &str| Some(s.to_string());
    assert_eq!(
        titles().await,
        vec![
            (1, some("Bot-It, PupBox")),
            (2, some("The Crossing")),
            (3, some("Episode 3")),
            (4, some("Kept Title")),
            (5, some("Sin of the Forest")),
        ],
        "a placeholder gives way to the name's title, else to TMDB's current one; \
             a title of the season stands, one it lacks gives way to the name's"
    );
    // Sonarr renames S01E03: a new file at the slot, no row count change.
    let renamed = dir.join("Tank - S01E03 - Mentos and Soda WEBDL-720p.mkv");
    std::fs::write(&renamed, b"").unwrap();
    sqlx::query(
        "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
    )
    .bind(renamed.to_str().unwrap())
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE episodes SET file_id = (SELECT id FROM media_files WHERE path = ?) \
             WHERE file_id = ?",
    )
    .bind(renamed.to_str().unwrap())
    .bind(files[2])
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(title_placeholders_by_name(&db).await.unwrap(), 1);
    assert_eq!(titles().await[2], (3, some("Mentos and Soda")));
    let again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(again.checked, 1, "a renamed file re-decides its show");
    assert_eq!(
        titles().await[2],
        (3, some("Mentos and Soda")),
        "and the name's title stays"
    );
    let settled = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(settled.checked, 0);
    assert_eq!(title_placeholders_by_name(&db).await.unwrap(), 0);
}

// One Piece (live 2026-11-28): TMDB's own seasons (61, 16, 14, ...) are
// not TVDB's (8, 22, 17, ...), so every row past season 2 was looked up
// at a TMDB episode that is another one or none (untitled, negcache
// spent). The "TVDB Order" group maps each TVDB slot onto its TMDB
// episode and carries its name, so the show's rows take titles from it.
// Reduced: own seasons 3, 2; TVDB order 2, 3. A show whose own seasons
// fit (My Hero Academia) never asks for its groups.
#[tokio::test]
async fn a_tvdb_ordered_show_takes_its_titles_from_the_tvdb_order_group() {
    let root = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let one_piece = seed_show(&db, "One Piece", 37854, Some(81797)).await;
    let hero = seed_show(&db, "My Hero Academia", 65930, None).await;
    for (show, season, episode) in [
        (one_piece, 1, 1),
        (one_piece, 1, 2),
        (one_piece, 2, 1),
        (one_piece, 2, 2),
        (one_piece, 2, 3),
        (hero, 1, 1),
    ] {
        let path = root.path().join(format!("{show}-S{season}E{episode}.mkv"));
        seed_episode_at(&db, show, season, episode, &path, 1080).await;
    }
    // S02E03 went untitled with its retry budget spent.
    sqlx::query(
        "UPDATE episodes SET title = NULL, air_date = NULL, tmdb_lookup_attempts = ?, \
             tmdb_lookup_failed_at = 't' WHERE show_id = ? AND season = 2 AND episode = 3",
    )
    .bind(EPISODE_LOOKUP_MAX_ATTEMPTS)
    .bind(one_piece)
    .execute(&db.pool)
    .await
    .unwrap();
    let seasons = |sizes: &[i64]| {
        let seasons: Vec<serde_json::Value> = sizes
            .iter()
            .enumerate()
            .map(|(n, count)| serde_json::json!({"season_number": n, "episode_count": count}))
            .collect();
        serde_json::json!({ "name": "x", "seasons": seasons }).to_string()
    };
    let episode = |order: usize, season: i64, number: i64, name: &str| {
        serde_json::json!({"order": order, "season_number": season,
                               "episode_number": number, "name": name, "air_date": "1999-10-20"})
    };
    let (op_details, mha_details) = (seasons(&[1, 3, 2]), seasons(&[0, 13]));
    let op_groups = serde_json::json!({"results": [
        {"id": "wiki", "type": 1, "name": "Wikipedia Seasons"},
        {"id": "tvdb", "type": 1, "name": "TVDB Order"},
    ]})
    .to_string();
    let tvdb = serde_json::json!({"groups": [
        {"order": 0, "episodes": [episode(0, 0, 1, "A special")]},
        {"order": 1, "episodes": [episode(1, 1, 2, "Buggy"), episode(0, 1, 1, "Romance Dawn")]},
        {"order": 2, "episodes": [
            episode(0, 1, 3, "Syrup Village"), episode(1, 2, 1, "Baratie"),
            episode(2, 2, 2, "Zeff"),
        ]},
    ]})
    .to_string();
    let stub = StubServer::start(move |raw| {
        let (path, _) = request(raw);
        let body = match path.as_str() {
            "/tv/37854" => op_details.clone(),
            "/tv/37854/episode_groups" => op_groups.clone(),
            "/tv/episode_group/tvdb" => tvdb.clone(),
            "/tv/65930" => mha_details.clone(),
            _ => return (404, "{}".into()),
        };
        (200, body)
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let report = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(
        (
            report.checked,
            report.regrouped,
            report.episodes,
            report.transient
        ),
        (2, 1, 5, 0)
    );
    let titles: Vec<(i64, i64, Option<String>, i64)> = sqlx::query_as(
        "SELECT season, episode, title, tmdb_lookup_attempts FROM episodes \
             WHERE show_id = ? ORDER BY season, episode",
    )
    .bind(one_piece)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let name = |s: &str| Some(s.to_string());
    assert_eq!(
        titles,
        vec![
            (1, 1, name("Romance Dawn"), 0),
            (1, 2, name("Buggy"), 0),
            (2, 1, name("Syrup Village"), 0),
            (2, 2, name("Baratie"), 0),
            (2, 3, name("Zeff"), 0),
        ],
        "every row takes its TVDB-order title, the spent negcache included"
    );
    let hero_title: Option<String> = sqlx::query_scalar(
        "SELECT title FROM episodes WHERE show_id = ? AND season = 1 AND episode = 1",
    )
    .bind(hero)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        hero_title,
        name("from the wrong series"),
        "own seasons fit: untouched"
    );
    assert_eq!(stub.hit_count_containing("/tv/65930/episode_groups"), 0);
    // Only the season listings the by-name titles read; no episode lookups.
    assert_eq!(stub.hit_count_containing("/episode/"), 0);

    // Settled: the next pass asks nothing.
    tmdb.begin_scan();
    let before = stub.total_hits();
    let again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    assert_eq!(again, GroupReconcileReport::default());
    assert_eq!(stub.total_hits(), before);

    // A later lookup (a row emptied, a new file) goes through the group.
    sqlx::query(
        "UPDATE episodes SET title = NULL WHERE show_id = ? AND season = 2 AND episode = 2",
    )
    .bind(one_piece)
    .execute(&db.pool)
    .await
    .unwrap();
    tmdb.begin_scan();
    assert_eq!(
        refetch_episodes(&db, &tmdb, &[(one_piece, 2, 2)])
            .await
            .unwrap(),
        1
    );
    let refetched: Option<String> = sqlx::query_scalar(
        "SELECT title FROM episodes WHERE show_id = ? AND season = 2 AND episode = 2",
    )
    .bind(one_piece)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(refetched, name("Baratie"));
    // Only the season listings the by-name titles read; no episode lookups.
    assert_eq!(stub.hit_count_containing("/episode/"), 0);
}

// One Piece (live 2026-11-28): "Season 15/One Piece - 517 [1080p].mkv"
// and 34 more were left unnumbered. Sonarr's seasons are TVDB's; TMDB's
// own seasons do not fit them (its season 2 is shorter than the
// library's), its "TVDB Order" group does, so the number is counted
// through that group. Reduced here: TVDB order 2, 4, 2 episodes.
// My Hero Academia: TMDB's own seasons fit, "- 01v2" is S01E01 and its
// title comes from TMDB. A number landing outside its folder's season,
// or under orderings that disagree, stays unplaced.
#[tokio::test]
async fn absolute_numbers_take_the_slot_every_fitting_season_order_gives() {
    let root = tempdir().unwrap();
    let op = root.path().join("One Piece");
    let mha = root.path().join("My Hero Academia");
    for dir in [&op, &mha] {
        for season in ["Season 1", "Season 2", "Season 3"] {
            std::fs::create_dir_all(dir.join(season)).unwrap();
        }
    }
    let db = Db::connect_memory().await.unwrap();
    let one_piece = seed_show(&db, "One Piece", 37854, None).await;
    let hero = seed_show(&db, "My Hero Academia", 65930, None).await;
    sqlx::query("UPDATE shows SET tmdb_match_rule = ?, content_rating = 'TV-14'")
        .bind(SHOW_MATCH_RULE)
        .execute(&db.pool)
        .await
        .unwrap();
    let file = |dir: &Path, season: &str, name: &str| {
        let path = dir.join(season).join(name);
        std::fs::write(&path, b"").unwrap();
        path
    };
    seed_episode_at(
        &db,
        one_piece,
        1,
        2,
        &file(&op, "Season 1", "One Piece - S01E02.mkv"),
        1080,
    )
    .await;
    seed_episode_at(
        &db,
        one_piece,
        2,
        4,
        &file(&op, "Season 2", "One Piece - S02E04.mkv"),
        1080,
    )
    .await;
    seed_episode_at(
        &db,
        hero,
        2,
        1,
        &file(&mha, "Season 2", "My Hero Academia - S02E01.mkv"),
        1080,
    )
    .await;
    // 7 is TVDB S03E01; 8 is S03E02 and already has a row at episode 0
    // (an index before this pass); 5 is S02E03, not in "Season 3".
    let unbound = seed_unbound_file(
        &db,
        &file(&op, "Season 3", "One Piece - 007 [1080p].mkv"),
        1080,
    )
    .await;
    let held = file(&op, "Season 3", "One Piece - 008 [1080p].mkv");
    seed_episode_at(&db, one_piece, 3, 0, &held, 1080).await;
    let held_ep: i64 =
        sqlx::query_scalar("SELECT id FROM episodes WHERE show_id = ? AND season = 3")
            .bind(one_piece)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let misfiled = seed_unbound_file(
        &db,
        &file(&op, "Season 3", "One Piece - 005 [1080p].mkv"),
        1080,
    )
    .await;
    let origin = seed_unbound_file(
        &db,
        &file(
            &mha,
            "Season 1",
            "[ZetaRebel] My Hero Academia - 01v2 - Origin (BD 1080p).mkv",
        ),
        1080,
    )
    .await;
    let groups = |sizes: &[usize]| {
        let groups: Vec<serde_json::Value> = sizes
                .iter()
                .enumerate()
                .map(|(order, n)| serde_json::json!({"order": order, "episodes": vec![serde_json::json!({}); *n]}))
                .collect();
        serde_json::json!({ "groups": groups }).to_string()
    };
    let seasons = |sizes: &[i64]| {
        let seasons: Vec<serde_json::Value> = sizes
            .iter()
            .enumerate()
            .map(|(n, count)| serde_json::json!({"season_number": n, "episode_count": count}))
            .collect();
        serde_json::json!({ "name": "x", "seasons": seasons }).to_string()
    };
    // Specials first in each: TMDB's own seasons 5, 3 (season 2 too short
    // for S02E04); "TVDB Order" 2, 4, 2; "Wikipedia" 1, 7 (season 1 too
    // short for S01E02); a story-arc group (not an air-date order).
    let (op_details, op_groups) = (
        seasons(&[3, 5, 3]),
        serde_json::json!({"results": [
            {"id": "tvdb", "type": 1}, {"id": "wiki", "type": 1}, {"id": "arcs", "type": 5},
        ]})
        .to_string(),
    );
    let (tvdb, wiki, mha_details) = (
        groups(&[9, 2, 4, 2]),
        groups(&[9, 1, 7]),
        seasons(&[2, 13, 25]),
    );
    let stub = StubServer::start(move |raw| {
        let (path, _) = request(raw);
        let body = match path.as_str() {
            "/tv/37854" => op_details.clone(),
            "/tv/37854/episode_groups" => op_groups.clone(),
            "/tv/episode_group/tvdb" => tvdb.clone(),
            "/tv/episode_group/wiki" => wiki.clone(),
            "/tv/65930" => mha_details.clone(),
            "/tv/65930/season/1/episode/1" => {
                serde_json::json!({"name": "Izuku Midoriya: Origin", "air_date": "2016-04-03"})
                    .to_string()
            }
            _ => return (404, "{}".to_string()),
        };
        (200, body)
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(report.absolute_placed, 3);
    let slot = |file: i64| {
        let db = db.clone();
        async move {
            sqlx::query_as::<_, (i64, i64, i64, i64, Option<String>)>(
                "SELECT id, show_id, season, episode, title FROM episodes WHERE file_id = ?",
            )
            .bind(file)
            .fetch_optional(&db.pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        slot(unbound).await.map(|r| (r.1, r.2, r.3)),
        Some((one_piece, 3, 1))
    );
    let held_id = seed_file_id(&db, &held).await;
    let moved = slot(held_id).await.unwrap();
    assert_eq!(
        (moved.0, moved.2, moved.3),
        (held_ep, 3, 2),
        "the row moves, keeping its id"
    );
    assert_eq!(
        slot(misfiled).await,
        None,
        "S02E03 is not in its Season 3 folder"
    );
    let hero_row = slot(origin).await.unwrap();
    assert_eq!(
        (hero_row.1, hero_row.2, hero_row.3, hero_row.4.as_deref()),
        (hero, 1, 1, Some("Izuku Midoriya: Origin"))
    );
    assert!(
        !stub.hits().iter().any(|h| h.contains("/tv/37854/season/")),
        "a slot placed by a group is not looked up by TMDB's own seasons"
    );
    // The unplaced file is not checked again on the next scan.
    tmdb.begin_scan();
    let before = stub.total_hits();
    let second = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(second.absolute_placed, 0);
    assert_eq!(stub.hits()[before..].to_vec(), Vec::<String>::new());
}

// Live 2026-11-29: "Season 1/family.ties.121.dvdrip-dimension.avi" (Sonarr
// S01E21) and "Season 1/A. 1 Anthony's Friend.mp4" (The Wiggles S01E01)
// had no episode number. DBZ's "Dragonball.Z.-.104.-" in "Season 1"
// reads as S01E04 the same way, but is absolute episode 104 (its
// sibling "-.038.-" is S01E38), so it stays unplaced. A title TMDB does
// not give, or a slot another file holds, places nothing.
#[tokio::test]
async fn in_season_numbers_place_only_what_their_folder_and_title_confirm() {
    let root = tempdir().unwrap();
    let (ties, dbz, wiggles) = (
        root.path().join("Family Ties"),
        root.path().join("Dragon Ball Z"),
        root.path().join("The Wiggles"),
    );
    for dir in [&ties, &dbz, &wiggles] {
        std::fs::create_dir_all(dir.join("Season 1")).unwrap();
    }
    // More than one season folder: a lone "Season 1" reads "- 104 -" as
    // S01E104 at parse time.
    std::fs::create_dir_all(dbz.join("Season 2")).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let family = seed_show(&db, "Family Ties", 496, None).await;
    let dragon = seed_show(&db, "Dragon Ball Z", 12971, None).await;
    let band = seed_show(&db, "The Wiggles", 34921, None).await;
    sqlx::query("UPDATE shows SET tmdb_match_rule = ?, content_rating = 'TV-G'")
        .bind(SHOW_MATCH_RULE)
        .execute(&db.pool)
        .await
        .unwrap();
    let file = |dir: &Path, name: &str| {
        let path = dir.join("Season 1").join(name);
        std::fs::write(&path, b"").unwrap();
        path
    };
    seed_episode_at(
        &db,
        family,
        1,
        1,
        &file(&ties, "Family.Ties.S01E01.mkv"),
        480,
    )
    .await;
    // Past TMDB's season 2 (no ordering fits the show); season 1 counts.
    std::fs::create_dir_all(ties.join("Season 2")).unwrap();
    let late = ties.join("Season 2").join("Family.Ties.S02E30.mkv");
    std::fs::write(&late, b"").unwrap();
    seed_episode_at(&db, family, 2, 30, &late, 480).await;
    seed_episode_at(
        &db,
        dragon,
        1,
        1,
        &file(&dbz, "Dragon.Ball.Z.S01E01.mkv"),
        1080,
    )
    .await;
    seed_episode_at(
        &db,
        dragon,
        1,
        38,
        &file(&dbz, "Dragonball.Z.-.038.-.1080p.mkv"),
        1080,
    )
    .await;
    seed_episode_at(
        &db,
        band,
        1,
        3,
        &file(&wiggles, "The.Wiggles.S01E03.mkv"),
        480,
    )
    .await;
    let ep21 = seed_unbound_file(
        &db,
        &file(&ties, "family.ties.121.dvdrip-dimension.avi"),
        480,
    )
    .await;
    let held = file(&ties, "family.ties.122.dvdrip-dimension.avi");
    seed_episode_at(&db, family, 0, 0, &held, 480).await;
    let held_ep: i64 =
        sqlx::query_scalar("SELECT id FROM episodes WHERE show_id = ? AND season = 0")
            .bind(family)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let absolute =
        seed_unbound_file(&db, &file(&dbz, "Dragonball.Z.-.104.-.1080p.mkv"), 1080).await;
    let titled = seed_unbound_file(&db, &file(&wiggles, "A. 1 Anthony's Friend.mp4"), 480).await;
    let untitled = seed_unbound_file(&db, &file(&wiggles, "B. 2 Wrong Title.mp4"), 480).await;
    let taken = seed_unbound_file(&db, &file(&wiggles, "C. 3 Murray's Shirt.mp4"), 480).await;
    let seasons = |count: i64| {
        serde_json::json!({"name": "x", "seasons": [
            {"season_number": 0, "episode_count": 2},
            {"season_number": 1, "episode_count": count},
            {"season_number": 2, "episode_count": 22},
        ]})
        .to_string()
    };
    let named = |name: &str| serde_json::json!({"name": name}).to_string();
    let stub = StubServer::start(move |raw| {
        let (path, _) = request(raw);
        let body = match path.as_str() {
            "/tv/496" => seasons(22),
            "/tv/12971" => seasons(39),
            "/tv/34921" => seasons(13),
            "/tv/34921/season/1/episode/1" => named("Anthony's Friend"),
            "/tv/34921/season/1/episode/2" => named("Foodman"),
            "/tv/34921/season/1/episode/3" => named("Murray's Shirt"),
            "/tv/496/season/1/episode/21" => named("Stage Fright"),
            _ => return (404, "{}".to_string()),
        };
        (200, body)
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(report.absolute_placed, 3);
    let slot = |file: i64| {
        let db = db.clone();
        async move {
            sqlx::query_as::<_, (i64, i64, i64, i64, Option<String>)>(
                "SELECT id, show_id, season, episode, title FROM episodes WHERE file_id = ?",
            )
            .bind(file)
            .fetch_optional(&db.pool)
            .await
            .unwrap()
        }
    };
    let row = slot(ep21).await.unwrap();
    assert_eq!(
        (row.1, row.2, row.3, row.4.as_deref()),
        (family, 1, 21, Some("Stage Fright"))
    );
    let held_id = seed_file_id(&db, &held).await;
    let moved = slot(held_id).await.unwrap();
    assert_eq!(
        (moved.0, moved.2, moved.3),
        (held_ep, 1, 22),
        "the row keeps its id"
    );
    assert_eq!(slot(absolute).await, None, "104 is absolute in this folder");
    let row = slot(titled).await.unwrap();
    assert_eq!(
        (row.1, row.2, row.3, row.4.as_deref()),
        (band, 1, 1, Some("Anthony's Friend"))
    );
    assert_eq!(slot(untitled).await, None, "TMDB's S01E02 is Foodman");
    assert_eq!(slot(taken).await, None, "S01E03 has a row");
    assert_eq!(stub.hit_count_containing("/tv/12971/season/"), 0);
    // Unplaced files are not looked up again on the next scan.
    tmdb.begin_scan();
    let before = stub.total_hits();
    let second = reconcile_show_matches(&db, &tmdb).await.unwrap();
    assert_eq!(second.absolute_placed, 0);
    assert_eq!(stub.hits()[before..].to_vec(), Vec::<String>::new());
}

// The Wiggles (live 2026-11-29): Amazon's "S02E04.Your.Body" held S02E04
// "Dressing Up" while "WIGGLES TV - S2 - 04 - DRESSING UP" stayed unbound,
// and "S01E03.Jeff.The.Mechanic" held S01E03 "Murray's Shirt" while "C. 3
// Murray's Shirt" did. A holder named for its own slot, or a file of lower
// resolution than the holder, keeps the slot.
#[tokio::test]
async fn a_held_slot_goes_to_the_file_its_title_names() {
    let root = tempdir().unwrap();
    let show_dir = root.path().join("The Wiggles");
    for season in ["Season 1", "Season 2"] {
        std::fs::create_dir_all(show_dir.join(season)).unwrap();
    }
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "The Wiggles", 34921, None).await;
    let file = |season: &str, name: &str| {
        let path = show_dir.join(season).join(name);
        std::fs::write(&path, b"").unwrap();
        path
    };
    let held = [
        (
            1,
            3,
            "Murray's Shirt",
            "The.Wiggles.S01E03.Jeff.The.Mechanic.mkv",
            480,
        ),
        (
            1,
            5,
            "Jeff the Mechanic",
            "The.Wiggles.S01E05.Lilly.mkv",
            480,
        ),
        (2, 4, "Dressing Up", "The.Wiggles.S02E04.Your.Body.mkv", 480),
        (2, 5, "Your Body", "The.Wiggles.S02E05.Your.Body.mkv", 480),
        (2, 6, "Play", "The.Wiggles.S02E06.Dressing.Up.mkv", 1080),
    ];
    for (season, episode, title, name, height) in held {
        let path = file(&format!("Season {season}"), name);
        seed_episode_at(&db, show, season, episode, &path, height).await;
        sqlx::query(
            "UPDATE episodes SET title = ? WHERE show_id = ? AND season = ? AND episode = ?",
        )
        .bind(title)
        .bind(show)
        .bind(season)
        .bind(episode)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let murray = seed_unbound_file(&db, &file("Season 1", "C. 3 Murray's Shirt.mp4"), 576).await;
    let dressing = seed_unbound_file(
        &db,
        &file("Season 2", "WIGGLES TV - S2 - 04 - DRESSING UP.mp4"),
        576,
    )
    .await;
    let body = seed_unbound_file(
        &db,
        &file("Season 2", "WIGGLES TV - S2 - 05 - YOUR BODY.mp4"),
        576,
    )
    .await;
    let play = seed_unbound_file(
        &db,
        &file("Season 2", "WIGGLES TV - S2 - 06 - PLAY.mp4"),
        576,
    )
    .await;
    let ids_before: Vec<i64> = sqlx::query_scalar("SELECT id FROM episodes ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(repoint_mistitled_slots(&db).await.unwrap(), 2);
    let slot_of = |file: i64| {
        let db = db.clone();
        async move {
            sqlx::query_as::<_, (i64, i64)>(
                "SELECT season, episode FROM episodes WHERE file_id = ?",
            )
            .bind(file)
            .fetch_optional(&db.pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(slot_of(murray).await, Some((1, 3)));
    assert_eq!(slot_of(dressing).await, Some((2, 4)));
    assert_eq!(
        slot_of(body).await,
        None,
        "the holder is named for its slot"
    );
    assert_eq!(
        slot_of(play).await,
        None,
        "the holder is 1080p, the file 576p"
    );
    let ids_after: Vec<i64> = sqlx::query_scalar("SELECT id FROM episodes ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(ids_after, ids_before, "rows keep their ids and watch state");
    // The displaced files, now unbound, do not take the slots back.
    assert_eq!(repoint_mistitled_slots(&db).await.unwrap(), 0);
}

async fn seed_file_id(db: &Db, path: &Path) -> i64 {
    sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path.to_str().unwrap())
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

// Steins;Gate (live 2026-11-28): "S01E01 - Turning Point.mkv" and its 23
// siblings parsed as S0E0. The first took that slot (and gathered watch
// progress); the rest stayed unbound. Parsed now, the S0E0 row moves to
// S01E01 keeping its id, and the rest attach to their slots.
#[tokio::test]
async fn s0e0_rows_move_to_the_slot_their_file_now_parses_to() {
    let root = tempdir().unwrap();
    let dir = root.path().join("Steins;Gate").join("Season 1");
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "Steins;Gate", 42509, None).await;
    let first = dir.join("S01E01 - Turning Point.mkv");
    std::fs::write(&first, b"").unwrap();
    let f1 = seed_episode_at(&db, show, 0, 0, &first, 1080).await;
    let ep_id: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ?")
        .bind(f1)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
             VALUES ('u', 'episode', ?, 600, 1400, 't', 0)",
        )
        .bind(ep_id)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut rest = Vec::new();
    for (e, title) in [(2, "Time Travel Paranoia"), (3, "Parallel World Paranoia")] {
        let path = dir.join(format!("S01E{e:02} - {title}.mkv"));
        std::fs::write(&path, b"").unwrap();
        rest.push(seed_unbound_file(&db, &path, 1080).await);
    }
    let report = fold_stray_folder_episodes(&db).await.unwrap();
    assert_eq!((report.reslotted, report.attached), (1, 2));
    let want: BTreeSet<_> = [
        (show, 1, 1, f1),
        (show, 1, 2, rest[0]),
        (show, 1, 3, rest[1]),
    ]
    .into();
    assert_eq!(episode_slots(&db).await, want);
    let kept: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ?")
        .bind(f1)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(kept, ep_id, "the row and its watch state stay");
    let again = fold_stray_folder_episodes(&db).await.unwrap();
    assert_eq!((again.reslotted, again.attached), (0, 0));
}

// "Dora.13.Surprise.TVRip.640x480" was filed at S40E480 (live
// 2026-11-28): the resolution read as a marker. The row goes back to
// the unnumbered slot its name gives it.
#[tokio::test]
async fn a_row_filed_by_a_resolution_loses_that_slot() {
    let root = tempdir().unwrap();
    let dir = root.path().join("Dora the Explorer").join("Season 1");
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "Dora the Explorer", 79, None).await;
    let real = dir.join("Dora.the.Explorer.S01E01.The.Legend.of.the.Big.Red.Chicken.mkv");
    std::fs::write(&real, b"").unwrap();
    let f1 = seed_episode_at(&db, show, 1, 1, &real, 480).await;
    let both = dir.join("Dora.the.Explorer.S01E02.Lost.and.Found.720x480.mkv");
    std::fs::write(&both, b"").unwrap();
    let f2 = seed_episode_at(&db, show, 1, 2, &both, 480).await;
    let odd = dir.join("Dora.13.Surprise.TVRip.640x480.HebDub-Hebits.avi");
    std::fs::write(&odd, b"").unwrap();
    let f3 = seed_episode_at(&db, show, 40, 480, &odd, 480).await;
    let report = fold_stray_folder_episodes(&db).await.unwrap();
    assert_eq!(report.reslotted, 1);
    let want: BTreeSet<_> = [(show, 1, 1, f1), (show, 1, 2, f2), (show, 0, 0, f3)].into();
    assert_eq!(episode_slots(&db).await, want);
}

// "Season 2006/MythBusters - S2006E25 - Firearms Folklore" (live
// 2026-11-29) sat at S0E0 beside the folder's S04E24 and S04E26: the
// year marker names no season. The folder's rows say season 4, so the
// row moves to S04E25, keeping its id. A folder whose rows disagree, or
// a marker year that is not the folder's, leaves the row where it is.
#[tokio::test]
async fn a_year_season_file_takes_its_folder_season() {
    let root = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "MythBusters", 1428, None).await;
    let folder = |show: &str, season: &str| {
        let dir = root.path().join(show).join(season);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    };
    let y2006 = folder("MythBusters", "Season 2006");
    for (e, title) in [(24, "Concrete.Glider"), (26, "Anti-Gravity.Device")] {
        let path = y2006.join(format!("Mythbusters.S04E{e}.SDTV.{title}.avi"));
        std::fs::write(&path, b"").unwrap();
        seed_episode_at(&db, show, 4, e, &path, 480).await;
    }
    let odd = y2006.join("MythBusters - S2006E25 - Firearms Folklore WEBDL-720p.mkv");
    std::fs::write(&odd, b"").unwrap();
    let parked = seed_episode_at(&db, show, 0, 0, &odd, 720).await;
    let ep_id: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ?")
        .bind(parked)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    // A year folder holding two seasons' files gives no one season.
    let other = seed_show(&db, "Year Show", 4242, None).await;
    let y2015 = folder("Year Show", "Season 2015");
    for (s, e) in [(15, 1), (16, 1)] {
        let path = y2015.join(format!("Year.Show.S{s}E{e:02}.mkv"));
        std::fs::write(&path, b"").unwrap();
        seed_episode_at(&db, other, s, e, &path, 720).await;
    }
    let mixed = y2015.join("Year Show - S2015E02 - Something.mkv");
    std::fs::write(&mixed, b"").unwrap();
    let mixed = seed_episode_at(&db, other, 0, 0, &mixed, 720).await;
    let report = fold_stray_folder_episodes(&db).await.unwrap();
    assert_eq!(report.reslotted, 1);
    let slot: (i64, i64, i64) =
        sqlx::query_as("SELECT id, season, episode FROM episodes WHERE file_id = ?")
            .bind(parked)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(slot, (ep_id, 4, 25), "the row moves and keeps its id");
    assert!(
        report.refetch.contains(&(show, 4, 25)),
        "re-fetched for its title"
    );
    let stays: (i64, i64) =
        sqlx::query_as("SELECT season, episode FROM episodes WHERE file_id = ?")
            .bind(mixed)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(stays, (0, 0));
    // A 2007 marker in the 2006 folder is not that folder's year.
    let off = y2006.join("MythBusters - S2007E03 - Elsewhere.mkv");
    std::fs::write(&off, b"").unwrap();
    let off = seed_episode_at(&db, show, 0, 0, &off, 720).await;
    let again = fold_stray_folder_episodes(&db).await.unwrap();
    assert_eq!(again.reslotted, 0);
    let off_slot: (i64, i64) =
        sqlx::query_as("SELECT season, episode FROM episodes WHERE file_id = ?")
            .bind(off)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(off_slot, (0, 0));
}

// When the backfill already bound the file to its real slot, the S0E0
// row folds into that one: its watch state moves there.
#[tokio::test]
async fn an_s0e0_row_whose_file_also_holds_its_slot_folds_into_it() {
    let root = tempdir().unwrap();
    let dir = root.path().join("The Mandalorian").join("Season 03");
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "The Mandalorian", 82856, None).await;
    let path = dir.join("S03E02.mkv");
    std::fs::write(&path, b"").unwrap();
    let file = seed_episode_at(&db, show, 0, 0, &path, 2160).await;
    let parked: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ?")
        .bind(file)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    upsert_episode(&db, show, 3, 2, file, None).await.unwrap();
    sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
             VALUES ('u', 'episode', ?, 900, 2000, 't', 0)",
        )
        .bind(parked)
        .execute(&db.pool)
        .await
        .unwrap();
    fold_stray_folder_episodes(&db).await.unwrap();
    let slots: Vec<(i64, i64, i64)> =
        sqlx::query_as("SELECT id, season, episode FROM episodes WHERE file_id = ?")
            .bind(file)
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!((slots[0].1, slots[0].2), (3, 2));
    let watched: i64 = sqlx::query_scalar("SELECT media_id FROM media_watch_state")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(watched, slots[0].0);
}

// The slot's own watch state, marker and playlist entry win. The parked
// row's copies used to stay, under the id of a row that is gone.
#[tokio::test]
async fn a_folded_episode_leaves_no_rows_behind_when_the_slot_has_its_own() {
    let root = tempdir().unwrap();
    let dir = root.path().join("The Mandalorian").join("Season 03");
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "The Mandalorian", 82856, None).await;
    let path = dir.join("S03E02.mkv");
    std::fs::write(&path, b"").unwrap();
    let file = seed_episode_at(&db, show, 0, 0, &path, 2160).await;
    let parked: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ?")
        .bind(file)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    upsert_episode(&db, show, 3, 2, file, None).await.unwrap();
    let slot: i64 = sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ? AND season = 3")
        .bind(file)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    for (id, n) in [(parked, 900), (slot, 1200)] {
        for sql in [
            "INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, watched_at) \
                 VALUES ('u', 'episode', ?1, ?2, 't')",
            "INSERT INTO media_markers (media_kind, media_id, marker_type, start_secs, end_secs, updated_at) \
                 VALUES ('episode', ?1, 'intro', 0, ?2, 't')",
            "INSERT INTO playlist_items (playlist_id, media_kind, media_id, position, added_at) \
                 VALUES (1, 'episode', ?1, ?2, 't')",
        ] {
            sqlx::query(sql)
                .bind(id)
                .bind(n)
                .execute(&db.pool)
                .await
                .unwrap();
        }
    }
    fold_stray_folder_episodes(&db).await.unwrap();
    for (table, sql) in [
        (
            "media_watch_state",
            "SELECT media_id, position_secs FROM media_watch_state WHERE media_kind = 'episode'",
        ),
        (
            "media_markers",
            "SELECT media_id, end_secs FROM media_markers WHERE media_kind = 'episode'",
        ),
        (
            "playlist_items",
            "SELECT media_id, position FROM playlist_items WHERE media_kind = 'episode'",
        ),
    ] {
        let rows: Vec<(i64, i64)> = sqlx::query_as(sql).fetch_all(&db.pool).await.unwrap();
        assert_eq!(rows, vec![(slot, 1200)], "{table}");
    }
}

// "Doctor Who 2005 S09" (live 2026-11-28): a season-pack file with no
// episode number made a show of its own. It joins the series at season
// 9, episode 0, and its row goes.
#[tokio::test]
async fn a_season_pack_file_leaves_its_junk_row_for_the_series() {
    let root = tempdir().unwrap();
    let show_dir_path = root.path().join("Lost in Space (2018)");
    let pack = show_dir_path.join("Lost.in.Space.2018.S03.1080p.NF.WEB-DL.x264-GRP");
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::create_dir_all(show_dir_path.join("Season 1")).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let series = seed_show(&db, "Lost in Space (2018)", 75758, Some(343253)).await;
    let s1 = show_dir_path
        .join("Season 1")
        .join("Lost in Space (2018) - S01E01 - Impact.mkv");
    std::fs::write(&s1, b"").unwrap();
    seed_episode_at(&db, series, 1, 1, &s1, 1080).await;
    let junk = upsert_show(&db, "Lost in Space 2018 S03", "t", None)
        .await
        .unwrap();
    let path = pack.join("Lost.in.Space.2018.S03.1080p.NF.WEB-DL.x264-GRP.mkv");
    std::fs::write(&path, b"").unwrap();
    let file = seed_episode_at(&db, junk, 0, 0, &path, 1080).await;
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let name = path.file_name().unwrap().to_str().unwrap();
    let parsed = filename::classify(filename::RootKind::Shows, &path, name);
    backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
        .await
        .unwrap();
    reconcile_show_matches(&db, &tmdb).await.unwrap();
    let owner: Vec<(i64, i64, i64)> =
        sqlx::query_as("SELECT show_id, season, episode FROM episodes WHERE file_id = ?")
            .bind(file)
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(owner, vec![(series, 3, 0)]);
    assert_eq!(show_row(&db, junk).await, None);
}

#[test]
fn sample_clips_are_not_episodes() {
    for name in [
        "doctor.who.2005.s08.live.the.next.doctor.1080p.bluray.x264-shortbrehd.sample.mkv",
        "Sample.mkv",
        "Show.S01E01-sample.mkv",
        "show_s01e01_SAMPLE.mp4",
    ] {
        assert!(is_sample_file(name), "{name}");
    }
    for name in [
        "Samples of Life S01E01.mkv",
        "The Sample Show - S01E02.mkv",
        "sampler.mkv",
    ] {
        assert!(!is_sample_file(name), "{name}");
    }
}

// A Sonarr folder year is TVDB's: "Battlestar Galactica (2003)" holds the
// 2004 series (72 episodes, S1-S4). TMDB's 2003-filtered search returns
// only the two-episode miniseries, so the year-less search's candidates
// join the pool and the folder's size decides.
#[tokio::test]
async fn battlestar_galactica_2003_folder_is_the_2004_series_not_the_miniseries() {
    let root = tempdir().unwrap();
    let mut episodes = Vec::new();
    for (season, count) in [(1, 13), (2, 20), (3, 20), (4, 19)] {
        episodes.extend((1..=count).map(|e| (season, e)));
    }
    let dir = show_dir(
        root.path(),
        "Battlestar Galactica (2003)",
        "Battlestar Galactica (2003)",
        &episodes,
        None,
    );
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let file = episode_file(&dir, "Battlestar Galactica (2003)", 1, 1);
    let name = file.file_name().unwrap().to_str().unwrap();
    let ParsedName::Episode { show, .. } =
        filename::classify(filename::RootKind::Shows, &file, name)
    else {
        panic!("not an episode");
    };
    assert_eq!(show, "Battlestar Galactica (2003)");
    let m = tmdb.match_show_at(&show, &file, None, &[]).await.unwrap();
    assert_eq!(m.tmdb_id, 1972);
}

/// A media file no episode row holds (a copy an episode was taken from).
async fn seed_unbound_file(db: &Db, path: &Path, height: i64) -> i64 {
    sqlx::query(
        "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', 'mkv', 1, 'h264', ?, NULL, NULL, '[]', '[]', 't')",
    )
    .bind(path.to_str().unwrap())
    .bind(height)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path.to_str().unwrap())
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

/// Every episode as (show, season, episode, file).
async fn episode_slots(db: &Db) -> BTreeSet<(i64, i64, i64, i64)> {
    sqlx::query_as::<_, (i64, i64, i64, i64)>(
        "SELECT show_id, season, episode, file_id FROM episodes",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

// Production: "Scrubs.2026.S01E01" files keyed to the "scrubs" row of the
// 2001 series (4556) before matching read the folder, and took its
// S01E01-E09 slots by resolution, hiding the original files; the 2026
// row (295778) holds the same files. The original files go back to their
// slots, which keep their watch state, and the 2026 files stay only on
// the 2026 row.
#[tokio::test]
async fn revival_files_that_took_the_original_series_slots_give_them_back() {
    let root = tempdir().unwrap();
    let old = show_dir(
        root.path(),
        "Scrubs",
        "Scrubs",
        &[(1, 1), (1, 2), (1, 3), (1, 4), (1, 5)],
        None,
    );
    let new = show_dir(
        root.path(),
        "Scrubs (2026)",
        "Scrubs (2026)",
        &[(1, 1), (1, 2)],
        None,
    );
    let db = Db::connect_memory().await.unwrap();
    let original = seed_show(&db, "Scrubs", 4556, None).await;
    let revival = seed_show(&db, "Scrubs (2026)", 295778, None).await;
    let n1 = seed_episode_at(
        &db,
        original,
        1,
        1,
        &episode_file(&new, "Scrubs (2026)", 1, 1),
        1080,
    )
    .await;
    let n2 = seed_episode_at(
        &db,
        original,
        1,
        2,
        &episode_file(&new, "Scrubs (2026)", 1, 2),
        1080,
    )
    .await;
    let o3 = seed_episode_at(
        &db,
        original,
        1,
        3,
        &episode_file(&old, "Scrubs", 1, 3),
        480,
    )
    .await;
    upsert_episode(&db, revival, 1, 1, n1, None).await.unwrap();
    upsert_episode(&db, revival, 1, 2, n2, None).await.unwrap();
    let mut held = vec![(original, 1, 3, o3)];
    for e in [4, 5] {
        let f = seed_episode_at(
            &db,
            original,
            1,
            e,
            &episode_file(&old, "Scrubs", 1, e),
            480,
        )
        .await;
        held.push((original, 1, e, f));
    }
    let o1 = seed_unbound_file(&db, &episode_file(&old, "Scrubs", 1, 1), 480).await;
    let o2 = seed_unbound_file(&db, &episode_file(&old, "Scrubs", 1, 2), 480).await;
    let watched: i64 = sqlx::query_scalar(
        "SELECT id FROM episodes WHERE show_id = ? AND season = 1 AND episode = 1",
    )
    .bind(original)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at, completed) \
             VALUES ('u', 'episode', ?, 't', 1)",
    )
    .bind(watched)
    .execute(&db.pool)
    .await
    .unwrap();

    let report = fold_stray_folder_episodes(&db).await.unwrap();
    assert_eq!((report.repointed, report.moved, report.attached), (2, 0, 0));
    let mut want: BTreeSet<_> = [
        (original, 1, 1, o1),
        (original, 1, 2, o2),
        (revival, 1, 1, n1),
        (revival, 1, 2, n2),
    ]
    .into();
    want.extend(held);
    assert_eq!(episode_slots(&db).await, want);
    let still: i64 = sqlx::query_scalar("SELECT media_id FROM media_watch_state")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(still, watched, "the original S01E01 keeps its watch state");
    // A second pass changes nothing.
    let again = fold_stray_folder_episodes(&db).await.unwrap();
    assert_eq!((again.repointed, again.moved, again.attached), (0, 0, 0));
}

// Production: 42 "Dragon Ball" files sat in the "Dragon Ball Z" row and
// more were unbound, while the "Dragon Ball" row held 13. Strays with no
// displaced file of their own move to the folder's row; one that took a
// Z slot gives it back and then fills its own row's slot, like the
// unbound Dragon Ball file. A second copy of a held slot stays unbound,
// and a folder no row calls home is left alone.
#[tokio::test]
async fn files_filed_under_another_series_go_to_their_folders_row() {
    let root = tempdir().unwrap();
    let z = show_dir(
        root.path(),
        "Dragon Ball Z",
        "Dragon Ball Z",
        &[(1, 1), (1, 2), (1, 3), (1, 6), (1, 7)],
        None,
    );
    let db_dir = show_dir(
        root.path(),
        "Dragon Ball",
        "Dragon Ball",
        &[(1, 1), (1, 2), (1, 3), (1, 4), (1, 5)],
        None,
    );
    let lone = show_dir(
        root.path(),
        "Dragon Ball GT",
        "Dragon Ball GT",
        &[(1, 1)],
        None,
    );
    let db = Db::connect_memory().await.unwrap();
    let dbz = seed_show(&db, "Dragon Ball Z", 12971, None).await;
    let dragon = seed_show(&db, "Dragon Ball", 12609, None).await;
    let z1 = seed_episode_at(
        &db,
        dbz,
        1,
        1,
        &episode_file(&db_dir, "Dragon Ball", 1, 1),
        1080,
    )
    .await;
    let z2 = seed_episode_at(
        &db,
        dbz,
        1,
        2,
        &episode_file(&z, "Dragon Ball Z", 1, 2),
        1080,
    )
    .await;
    let z3 = seed_episode_at(
        &db,
        dbz,
        1,
        3,
        &episode_file(&z, "Dragon Ball Z", 1, 3),
        1080,
    )
    .await;
    let d4 = seed_episode_at(
        &db,
        dbz,
        1,
        4,
        &episode_file(&db_dir, "Dragon Ball", 1, 4),
        1080,
    )
    .await;
    let gt = seed_episode_at(
        &db,
        dbz,
        1,
        5,
        &episode_file(&lone, "Dragon Ball GT", 1, 1),
        1080,
    )
    .await;
    let d2 = seed_episode_at(
        &db,
        dragon,
        1,
        2,
        &episode_file(&db_dir, "Dragon Ball", 1, 2),
        1080,
    )
    .await;
    let d5 = seed_episode_at(
        &db,
        dragon,
        1,
        5,
        &episode_file(&db_dir, "Dragon Ball", 1, 5),
        1080,
    )
    .await;
    let mut held = vec![];
    for e in [6, 7] {
        let f = seed_episode_at(
            &db,
            dbz,
            1,
            e,
            &episode_file(&z, "Dragon Ball Z", 1, e),
            1080,
        )
        .await;
        held.push((dbz, 1, e, f));
    }
    let zo1 = seed_unbound_file(&db, &episode_file(&z, "Dragon Ball Z", 1, 1), 720).await;
    let d3 = seed_unbound_file(&db, &episode_file(&db_dir, "Dragon Ball", 1, 3), 1080).await;
    let copy = db_dir
        .join("Season 1")
        .join("Dragon Ball - S01E02 - Copy.mkv");
    std::fs::write(&copy, b"").unwrap();
    let d2_copy = seed_unbound_file(&db, &copy, 480).await;
    // An absolute number in a show with more than one season folder is
    // not placed (a lone "Season 1" would read it as S01E517).
    std::fs::create_dir_all(db_dir.join("Season 2")).unwrap();
    let bare = db_dir
        .join("Season 1")
        .join("Dragon Ball - 517 [1080p].mkv");
    std::fs::write(&bare, b"").unwrap();
    let unnumbered = seed_unbound_file(&db, &bare, 1080).await;
    assert!(matches!(
        filename::classify(
            filename::RootKind::Shows,
            &bare,
            "Dragon Ball - 517 [1080p].mkv"
        ),
        ParsedName::Episode { episode: 0, .. }
    ));

    let report = fold_stray_folder_episodes(&db).await.unwrap();
    assert_eq!((report.repointed, report.moved, report.attached), (1, 1, 2));
    let mut want: BTreeSet<_> = [
        (dbz, 1, 1, zo1),
        (dbz, 1, 2, z2),
        (dbz, 1, 3, z3),
        (dbz, 1, 5, gt),
        (dragon, 1, 1, z1),
        (dragon, 1, 2, d2),
        (dragon, 1, 3, d3),
        (dragon, 1, 4, d4),
        (dragon, 1, 5, d5),
    ]
    .into();
    want.extend(held);
    assert_eq!(episode_slots(&db).await, want);
    let unbound: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM media_files m WHERE NOT EXISTS \
             (SELECT 1 FROM episodes e WHERE e.file_id = m.id) ORDER BY m.id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(unbound, vec![d2_copy, unnumbered]);
}

fn keyless() -> TmdbClient {
    TmdbClient::new(None)
}

// An unbound "ONE.PIECE.2023" file keys to the anime's "one piece" row by
// name; that row has no file in the live-action folder, so the folder
// decides (111110), not the name.
#[tokio::test]
async fn an_unbound_file_of_another_folder_does_not_take_a_same_name_slot() {
    let root = tempdir().unwrap();
    let anime_dir = show_dir(
        root.path(),
        "One Piece",
        "One Piece",
        &[(1, 1), (1, 2)],
        None,
    );
    let live = root.path().join("ONE PIECE (2023)").join("Season 1");
    std::fs::create_dir_all(&live).unwrap();
    let db = Db::connect_memory().await.unwrap();
    let anime = seed_show(&db, "One Piece", 37854, None).await;
    for e in [1, 2] {
        seed_episode_at(
            &db,
            anime,
            1,
            e,
            &episode_file(&anime_dir, "One Piece", 1, e),
            1080,
        )
        .await;
    }
    let path = live.join("ONE.PIECE.2023.S01E05.EAT.AT.BARATIE.2160p.NF.WEB-DL.mkv");
    std::fs::write(&path, b"x").unwrap();
    let file_id = seed_unbound_file(&db, &path, 2160).await;
    let stub = tmdb_stub();
    let tmdb = client(&stub);
    tmdb.begin_scan();
    let name = path.file_name().unwrap().to_str().unwrap();
    let parsed = filename::classify(filename::RootKind::Shows, &path, name);
    backfill_metadata(&db, path.to_str().unwrap(), &parsed, &tmdb)
        .await
        .unwrap();
    let owner: Option<i64> = sqlx::query_scalar(
        "SELECT s.tmdb_id FROM episodes e JOIN shows s ON s.id = e.show_id \
             WHERE e.file_id = ?",
    )
    .bind(file_id)
    .fetch_optional(&db.pool)
    .await
    .unwrap()
    .flatten();
    assert_eq!(owner, Some(111110));
}

// Production after that scan: the three new Bake Off files have file rows
// and no episode row, and their slots are empty (the cascade took them).
// The next scan binds them with no TMDB key (no episode lookup can
// succeed): the files are unchanged, and the folder is the show's.
#[tokio::test]
async fn unbound_episode_files_take_their_empty_slots_on_the_next_scan() {
    let root = tempdir().unwrap();
    let show_dir = root.path().join("The Great British Bake Off");
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "The Great British Bake Off", 87012, None).await;
    let names = [
        (
            1,
            1,
            "The Great British Bake Off - S01E01 - Cakes WEBDL-1080p.mkv",
        ),
        (
            5,
            2,
            "The Great British Bake Off - S05E02 - Biscuits WEBDL-1080p.mkv",
        ),
        (
            6,
            2,
            "The Great British Bake Off - S06E02 - Biscuits WEBDL-1080p.mkv",
        ),
    ];
    let mut want = BTreeSet::new();
    let held = show_dir
        .join("Season 1")
        .join("The Great British Bake Off - S01E02 - Biscuits WEBDL-1080p.mkv");
    std::fs::create_dir_all(held.parent().unwrap()).unwrap();
    std::fs::write(&held, b"x").unwrap();
    let (size, mtime) = file_stat(&held).unwrap();
    let held_id = seed_episode_at(&db, show, 1, 2, &held, 1080).await;
    sqlx::query("UPDATE media_files SET size_bytes = ?, mtime = ? WHERE id = ?")
        .bind(size)
        .bind(&mtime)
        .bind(held_id)
        .execute(&db.pool)
        .await
        .unwrap();
    want.insert((show, 1, 2, held_id));
    for (season, episode, name) in names {
        let dir = show_dir.join(format!("Season {season}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, b"x").unwrap();
        let (size, mtime) = file_stat(&path).unwrap();
        let id = seed_unbound_file(&db, &path, 1080).await;
        sqlx::query("UPDATE media_files SET size_bytes = ?, mtime = ? WHERE id = ?")
            .bind(size)
            .bind(&mtime)
            .bind(id)
            .execute(&db.pool)
            .await
            .unwrap();
        want.insert((show, season, episode, id));
    }
    let roots = vec![LibraryRoot {
        path: root.path().to_path_buf(),
        kind: filename::RootKind::Shows,
    }];
    let report = scan_once(&db, &roots, &keyless()).await.unwrap();
    assert_eq!((report.files_added, report.errors), (0, 0), "all unchanged");
    assert_eq!(episode_slots(&db).await, want);
}

// Production 2026-11-28: Sonarr replaced three Bake Off files (dotted
// names, 1080p) with " - " named 1080p ones between scans. The scan
// indexed the new files before pruning the vanished ones, so each new
// file tied its slot's vanished incumbent on resolution and lost; the
// prune then deleted the incumbent's file row and, by cascade, the
// episode and its watch state. The new files had no episode row.
#[tokio::test]
#[cfg(unix)]
async fn a_replaced_episode_file_takes_over_its_slot_and_watch_state() {
    let stub_dir = tempdir().unwrap();
    let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
    let root = tempdir().unwrap();
    let show_dir = root.path().join("The Great British Bake Off");
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "The Great British Bake Off", 87012, None).await;
    let replaced = [
        (
            1,
            1,
            "The.Great.British.Bake.Off-S01E01-Cakes.WEBDL-1080p.mkv",
            "The Great British Bake Off - S01E01 - Cakes WEBDL-1080p.mkv",
        ),
        (
            5,
            2,
            "The.Great.British.Bake.Off-S05E02-Biscuits.WEBDL-1080p.mkv",
            "The Great British Bake Off - S05E02 - Biscuits WEBDL-1080p.mkv",
        ),
        (
            6,
            2,
            "The.Great.British.Bake.Off-S06E02-Biscuits.WEBDL-1080p.mkv",
            "The Great British Bake Off - S06E02 - Biscuits WEBDL-1080p.mkv",
        ),
    ];
    let mut episode_ids = Vec::new();
    for (season, episode, old, new) in replaced {
        let dir = show_dir.join(format!("Season {season}"));
        std::fs::create_dir_all(&dir).unwrap();
        // The old file is gone from disk; its rows are still there.
        seed_episode_at(&db, show, season, episode, &dir.join(old), 1080).await;
        std::fs::write(dir.join(new), b"x").unwrap();
        let id: i64 = sqlx::query_scalar(
            "SELECT id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
        )
        .bind(show)
        .bind(season)
        .bind(episode)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        episode_ids.push(id);
    }
    sqlx::query(
        "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at, completed) \
             VALUES ('u', 'episode', ?, 't', 1)",
    )
    .bind(episode_ids[0])
    .execute(&db.pool)
    .await
    .unwrap();

    let roots = vec![LibraryRoot {
        path: root.path().to_path_buf(),
        kind: filename::RootKind::Shows,
    }];
    let report = scan_once_with_probe_bin(&db, &roots, &keyless(), stub.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        (report.files_added, report.files_removed, report.errors),
        (3, 3, 0)
    );
    for ((season, episode, _, new), id) in replaced.iter().zip(&episode_ids) {
        let path: Option<(i64, String)> = sqlx::query_as(
            "SELECT e.id, m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
                 WHERE e.show_id = ? AND e.season = ? AND e.episode = ?",
        )
        .bind(show)
        .bind(season)
        .bind(episode)
        .fetch_optional(&db.pool)
        .await
        .unwrap();
        let (got_id, path) = path.unwrap_or_else(|| panic!("S{season}E{episode} has no row"));
        assert_eq!(got_id, *id, "the episode row (and its watch state) is kept");
        assert!(path.ends_with(new), "{path}");
    }
    let watched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(watched, 1);
    let unbound: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_files m WHERE NOT EXISTS \
             (SELECT 1 FROM episodes e WHERE e.file_id = m.id)",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(unbound, 0);
}

/// Replay [`reconcile_show_matches`] over a copy of a real library. Not
/// run by default: `SHOW_MATCH_REPLAY_DIR` names a directory holding
/// `prod.sqlite` (a media.db copy), `tree/tv_shows/` (the show folders,
/// files may be empty) and `tmdb.json` (canonical request key to TMDB body,
/// `null` for a 404). Requests the file lacks answer 500 (transient) and
/// are listed in `misses.txt`; the outcome goes to `result.json`.
#[tokio::test]
#[ignore = "needs SHOW_MATCH_REPLAY_DIR"]
async fn replay_real_library() {
    let dir = std::env::var("SHOW_MATCH_REPLAY_DIR").expect("SHOW_MATCH_REPLAY_DIR");
    let dir = PathBuf::from(dir);
    let db = Db::connect_memory().await.unwrap();
    sqlx::query("ATTACH DATABASE ? AS prod")
        .bind(dir.join("prod.sqlite").to_str().unwrap())
        .execute(&db.pool)
        .await
        .unwrap();
    for table in ["media_files", "shows", "episodes", "collection_items"] {
        let cols = |schema: &'static str| {
            sqlx::query_scalar::<_, String>("SELECT name FROM pragma_table_info(?, ?)")
                .bind(table)
                .bind(schema)
                .fetch_all(&db.pool)
        };
        let main = cols("main").await.unwrap();
        let prod: BTreeSet<String> = cols("prod").await.unwrap().into_iter().collect();
        let common: Vec<String> = main.into_iter().filter(|c| prod.contains(c)).collect();
        let common = common.join(", ");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO main.{table} ({common}) SELECT {common} FROM prod.{table}"
        )))
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let tree = format!("{}/", dir.join("tree").join("tv_shows").display());
    sqlx::query(
        "UPDATE media_files SET path = ? || substr(path, length('/media/tv_shows/') + 1) \
             WHERE path LIKE '/media/tv_shows/%'",
    )
    .bind(&tree)
    .execute(&db.pool)
    .await
    .unwrap();
    let before: Vec<(i64, Option<i64>, String)> =
        sqlx::query_as("SELECT id, tmdb_id, title FROM shows ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    let files_before: Vec<(i64, i64)> = sqlx::query_as("SELECT show_id, file_id FROM episodes")
        .fetch_all(&db.pool)
        .await
        .unwrap();

    let responses: BTreeMap<String, serde_json::Value> = serde_json::from_str(
        &std::fs::read_to_string(dir.join("tmdb.json")).unwrap_or("{}".into()),
    )
    .unwrap();
    let misses: Arc<Mutex<BTreeSet<String>>> = Arc::default();
    let seen = Arc::clone(&misses);
    let stub = StubServer::start(move |raw| {
        let (path, params) = request(raw);
        let mut key = path.clone();
        for (k, v) in &params {
            key.push_str(&format!("&{k}={v}"));
        }
        match responses.get(&key) {
            Some(serde_json::Value::Null) => (404, "{}".into()),
            Some(body) => (200, body.to_string()),
            None if path.contains("/season/") || path.ends_with("/content_ratings") => {
                (404, "{}".into())
            }
            None => {
                seen.lock().unwrap().insert(key);
                (500, "{}".into())
            }
        }
    });
    let tmdb = client(&stub);
    tmdb.begin_scan();
    // The scan's order: the unchanged-file backfill, then the passes.
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM media_files WHERE path >= ? AND path < ? ORDER BY path",
    )
    .bind(&tree)
    .bind(format!("{}0", tree.trim_end_matches('/')))
    .fetch_all(&db.pool)
    .await
    .unwrap();
    for path in &paths {
        let p = Path::new(path);
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // The walk skips a sample and the prune drops its row.
        if is_sample_file(name) {
            sqlx::query("DELETE FROM media_files WHERE path = ?")
                .bind(path)
                .execute(&db.pool)
                .await
                .unwrap();
            continue;
        }
        let parsed = filename::classify(filename::RootKind::Shows, p, name);
        backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
    }
    sqlx::query("DELETE FROM shows WHERE id NOT IN (SELECT DISTINCT show_id FROM episodes)")
        .execute(&db.pool)
        .await
        .unwrap();
    let slot_files_before: HashMap<i64, i64> =
        sqlx::query_as::<_, (i64, i64)>("SELECT id, file_id FROM episodes")
            .fetch_all(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .collect();
    let report = reconcile_show_matches(&db, &tmdb).await.unwrap();
    // Rows that kept their slot but now play another file.
    let mut repointed: Vec<serde_json::Value> = Vec::new();
    for (id, season, episode, title, file_id, path) in
        sqlx::query_as::<_, (i64, i64, i64, Option<String>, i64, String)>(
            "SELECT e.id, e.season, e.episode, e.title, e.file_id, m.path FROM episodes e \
                 JOIN media_files m ON m.id = e.file_id ORDER BY m.path",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
    {
        if slot_files_before
            .get(&id)
            .is_some_and(|before| *before != file_id)
        {
            repointed.push(serde_json::json!({
                "slot": [season, episode], "title": title,
                "path": path.strip_prefix(&tree).unwrap_or(&path),
            }));
        }
    }
    // The next scan's pass: everything already settled.
    let second = reconcile_show_matches(&db, &tmdb).await.unwrap();
    // The episode-order pass, then the next scan's (settled: nothing).
    type Slot = (i64, i64, i64);
    let titles = || async {
        sqlx::query_as::<_, (i64, i64, i64, Option<String>)>(
            "SELECT show_id, season, episode, title FROM episodes \
                 WHERE season >= 1 AND episode >= 1",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(show, s, e, t)| ((show, s, e), t))
        .collect::<BTreeMap<Slot, Option<String>>>()
    };
    let titles_before = titles().await;
    let group_requests_before = stub.total_hits();
    let groups = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    let placeholders = title_placeholders_by_name(&db).await.unwrap();
    let group_requests = stub.total_hits() - group_requests_before;
    let groups_again = reconcile_episode_groups(&db, &tmdb).await.unwrap();
    let placeholders_again = title_placeholders_by_name(&db).await.unwrap();
    let titles_after = titles().await;
    let grouped: Vec<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT id, title, tmdb_episode_group FROM shows WHERE tmdb_episode_group IS NOT NULL",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let regrouped: Vec<serde_json::Value> = grouped
        .iter()
        .map(|(show, title, group)| {
            let rows: Vec<(&Slot, &Option<String>)> =
                titles_after.iter().filter(|(k, _)| k.0 == *show).collect();
            let was = |k: &Slot| titles_before.get(k).cloned().flatten();
            let untitled_before = rows.iter().filter(|(k, _)| was(k).is_none()).count();
            let untitled_after = rows.iter().filter(|(_, t)| t.is_none()).count();
            let newly_titled = rows
                .iter()
                .filter(|(k, t)| was(k).is_none() && t.is_some())
                .count();
            let retitled = rows
                .iter()
                .filter(|(k, t)| was(k).is_some() && t.is_some() && was(k) != **t)
                .count();
            let cleared = rows
                .iter()
                .filter(|(k, t)| was(k).is_some() && t.is_none())
                .count();
            let samples: Vec<serde_json::Value> = rows
                .iter()
                .map(|(k, t)| serde_json::json!([k.1, k.2, was(k), t]))
                .collect();
            serde_json::json!({
                "show_id": show, "title": title, "group": group, "rows": rows.len(),
                "untitled_before": untitled_before, "untitled_after": untitled_after,
                "newly_titled": newly_titled, "retitled": retitled, "cleared": cleared,
                "rows_detail": samples,
            })
        })
        .collect();
    // The next scan's backfill: what it still asks TMDB for.
    tmdb.begin_scan();
    let first_scan_requests = stub.total_hits();
    for path in &paths {
        let p = Path::new(path);
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_sample_file(name) {
            continue;
        }
        let parsed = filename::classify(filename::RootKind::Shows, p, name);
        backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
    }
    let second_scan_requests = stub.total_hits() - first_scan_requests;
    let second_scan_hits: Vec<String> = stub.hits()[first_scan_requests..]
        .iter()
        .map(|p| {
            let (path, query) = p.split_once('?').unwrap_or((p, ""));
            let kept: Vec<&str> = query
                .split('&')
                .filter(|kv| kv.split('=').next() != Some("api_key"))
                .collect();
            format!("{path}?{}", kept.join("&"))
        })
        .collect();
    let second_scan_episode_requests = stub.hit_count_containing("/season/");
    let after: BTreeMap<i64, Option<i64>> =
        sqlx::query_as::<_, (i64, Option<i64>)>("SELECT id, tmdb_id FROM shows")
            .fetch_all(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .collect();
    let changes: Vec<serde_json::Value> = before
        .iter()
        .filter(|(id, tmdb_id, _)| after.get(id) != Some(tmdb_id))
        .map(|(id, tmdb_id, title)| {
            serde_json::json!({
                "show_id": id, "title": title, "before": tmdb_id,
                "after": after.get(id).copied().flatten(), "deleted": !after.contains_key(id),
            })
        })
        .collect();
    // Where a merged row's files went.
    let mut merged_into: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    for (show, file_id) in &files_before {
        if after.contains_key(show) {
            continue;
        }
        let owner: Option<i64> =
            sqlx::query_scalar("SELECT show_id FROM episodes WHERE file_id = ?")
                .bind(file_id)
                .fetch_optional(&db.pool)
                .await
                .unwrap();
        merged_into.entry(*show).or_default().extend(owner);
    }
    // Every file whose owning rows changed, grouped by (before, after).
    let mut owners_before: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    for (show, file_id) in &files_before {
        owners_before.entry(*file_id).or_default().insert(*show);
    }
    let mut owners_after: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    for (show, file_id) in sqlx::query_as::<_, (i64, i64)>("SELECT show_id, file_id FROM episodes")
        .fetch_all(&db.pool)
        .await
        .unwrap()
    {
        owners_after.entry(file_id).or_default().insert(show);
    }
    let mut moves: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for (file_id, was) in &owners_before {
        let now = owners_after.get(file_id).cloned().unwrap_or_default();
        if &now == was {
            continue;
        }
        let path: String = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
            .bind(file_id)
            .fetch_optional(&db.pool)
            .await
            .unwrap()
            .unwrap_or_else(|| "(sample, pruned)".to_string());
        let entry = moves
            .entry(format!("{was:?} -> {now:?}"))
            .or_insert((0, path));
        entry.0 += 1;
    }
    let mut attached: Vec<String> = Vec::new();
    for (file_id, now) in &owners_after {
        if owners_before.contains_key(file_id) {
            continue;
        }
        let path: String = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let folder = crate::show_match::show_folder(Path::new(&path))
            .map(|f| f.display().to_string())
            .unwrap_or_default();
        let slots: Vec<(i64, i64, i64)> =
            sqlx::query_as("SELECT show_id, season, episode FROM episodes WHERE file_id = ?")
                .bind(file_id)
                .fetch_all(&db.pool)
                .await
                .unwrap();
        attached.push(format!("{slots:?} {path}"));
        let entry = moves
            .entry(format!("unbound -> {now:?} in {folder}"))
            .or_insert((0, path));
        entry.0 += 1;
    }
    let shared_after = owners_after.values().filter(|o| o.len() > 1).count();
    let unbound_after: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_files m WHERE NOT EXISTS \
             (SELECT 1 FROM episodes e WHERE e.file_id = m.id)",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    // Display titles that changed, and why every file is still unbound.
    let titles_after: BTreeMap<i64, String> =
        sqlx::query_as::<_, (i64, String)>("SELECT id, title FROM shows")
            .fetch_all(&db.pool)
            .await
            .unwrap()
            .into_iter()
            .collect();
    let retitled: Vec<serde_json::Value> = before
        .iter()
        .filter_map(|(id, _, title)| {
            let now = titles_after.get(id)?;
            (now != title)
                .then(|| serde_json::json!({"show_id": id, "before": title, "after": now}))
        })
        .collect();
    let unbound_rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT m.id, m.path FROM media_files m WHERE NOT EXISTS \
             (SELECT 1 FROM episodes e WHERE e.file_id = m.id) \
             AND NOT EXISTS (SELECT 1 FROM movies v WHERE v.file_id = m.id) \
             AND m.path >= ? AND m.path < ? ORDER BY m.path",
    )
    .bind(&tree)
    .bind(format!("{}0", tree.trim_end_matches('/')))
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let mut unbound: Vec<serde_json::Value> = Vec::new();
    for (_, path) in &unbound_rows {
        let p = Path::new(path);
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let (season, episode) = match filename::classify(filename::RootKind::Shows, p, name) {
            ParsedName::Episode {
                season, episode, ..
            } => (season, episode),
            _ => (-1, -1),
        };
        let folder = crate::show_match::show_folder(p)
            .and_then(|f| f.to_str().map(str::to_string))
            .unwrap_or_default();
        let holder: Option<(i64, String)> = sqlx::query_as(
            "SELECT e.show_id, m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
                 WHERE e.season = ? AND e.episode = ? AND e.show_id IN \
                 (SELECT e2.show_id FROM episodes e2 JOIN media_files m2 ON m2.id = e2.file_id \
                  WHERE m2.path >= ? AND m2.path < ?) LIMIT 1",
        )
        .bind(season)
        .bind(episode)
        .bind(format!("{folder}/"))
        .bind(format!("{folder}0"))
        .fetch_optional(&db.pool)
        .await
        .unwrap();
        let reason = match (episode, holder) {
            (0, _) | (-1, _) => "unnumbered".to_string(),
            (_, Some((show, held))) => format!("slot held by show {show}: {held}"),
            (_, None) => "no row holds files in its folder".to_string(),
        };
        unbound.push(serde_json::json!({
            "path": path.strip_prefix(&tree).unwrap_or(path),
            "slot": [season, episode],
            "reason": reason,
        }));
    }
    // Files named by a series-wide number, or by no number the parser
    // reads, and where they sit now.
    let mut absolute: Vec<serde_json::Value> = Vec::new();
    for (show, title, season, episode, path, episode_title) in
        sqlx::query_as::<_, (i64, String, i64, i64, String, Option<String>)>(
            "SELECT s.id, s.title, e.season, e.episode, m.path, e.title FROM episodes e \
             JOIN shows s ON s.id = e.show_id JOIN media_files m ON m.id = e.file_id \
             WHERE e.episode > 0 ORDER BY m.path",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
    {
        let name = Path::new(&path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let number = filename::absolute_number(name);
        let unparsed = !matches!(
            filename::classify(filename::RootKind::Shows, Path::new(&path), name),
            ParsedName::Episode { episode, .. } if episode > 0
        );
        if number.is_some() || unparsed {
            absolute.push(serde_json::json!({
                "show_id": show, "title": title, "number": number,
                "slot": [season, episode], "episode_title": episode_title,
                "path": path.strip_prefix(&tree).unwrap_or(&path),
            }));
        }
    }
    let misses: Vec<String> = misses.lock().unwrap().iter().cloned().collect();
    std::fs::write(dir.join("misses.txt"), misses.join("\n")).unwrap();
    std::fs::write(
        dir.join("result.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "checked": report.checked, "rematched": report.rematched,
            "merged": report.merged, "transient": report.transient,
            "folded": report.folded, "file_moves": moves, "shared_after": shared_after,
            "unbound_after": unbound_after, "attached": attached,
            "second_pass": format!("{second:?}"), "strays_moved": report.strays_moved,
            "strays_repointed": report.strays_repointed,
            "orphans_attached": report.orphans_attached,
            "reslotted": report.reslotted, "retitled_count": report.retitled,
            "rekeyed": report.rekeyed, "absolute_placed": report.absolute_placed,
            "title_repointed": report.title_repointed, "repointed": repointed,
            "absolute": absolute,
            "retitled": retitled, "unbound": unbound,
            "changes": changes, "merged_into": merged_into, "after": after,
            "requests": first_scan_requests,
            "second_scan_requests": second_scan_requests,
            "second_scan_hits": second_scan_hits,
            "episode_requests_both_scans": second_scan_episode_requests,
            "episode_requests": stub.hit_count_containing("/season/"),
            "groups": format!("{groups:?}"), "groups_again": format!("{groups_again:?}"),
            "placeholders": placeholders, "placeholders_again": placeholders_again,
            "group_requests": group_requests, "regrouped": regrouped,
        }))
        .unwrap(),
    )
    .unwrap();
}
