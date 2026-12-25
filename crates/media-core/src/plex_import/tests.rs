//! On made-up databases (tests/fixtures/plex): they find bugs, they do not
//! measure how well a real library matches.

use std::path::Path;

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, SqlitePool};

use super::*;
use crate::db::Db;
use fixture::{New, PlexDb};

#[path = "../../tests/fixtures/plex/fixture.rs"]
mod fixture;

const DAY: i64 = 86_400;

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(1_790_000_000, 0).unwrap()
}

fn ago(days: i64) -> Option<i64> {
    Some(now().timestamp() - days * DAY)
}

fn opts() -> Options {
    Options {
        now: now(),
        old_positions: false,
    }
}

/// An Emerald library under /media, no TMDB ids unless given.
struct Emerald {
    pool: SqlitePool,
}

impl Emerald {
    async fn new() -> Self {
        Emerald {
            pool: Db::connect_memory().await.unwrap().pool,
        }
    }

    async fn sql(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&self.pool)
            .await
            .unwrap_or_else(|e| panic!("{e}: {sql}"));
    }

    async fn file(&self, path: &str, size: i64) -> i64 {
        sqlx::query(
            "INSERT INTO media_files (path, size_bytes, mtime, duration_secs, audio_tracks_json, \
             subtitle_tracks_json, scanned_at) VALUES (?, ?, 't', 3600, '[]', '[]', 't')",
        )
        .bind(path)
        .bind(size)
        .execute(&self.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn movie(&self, tmdb: Option<i64>, title: &str, year: Option<i64>, path: &str) -> i64 {
        let file = self.file(path, 1).await;
        sqlx::query(
            "INSERT INTO movies (tmdb_id, title, year, added_at, file_id) VALUES (?, ?, ?, 't', ?)",
        )
        .bind(tmdb)
        .bind(title)
        .bind(year)
        .bind(file)
        .execute(&self.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn show(&self, tvdb: Option<i64>, title: &str, year: Option<i64>) -> i64 {
        sqlx::query(
            "INSERT INTO shows (tvdb_id, title, norm_title, year, added_at) \
             VALUES (?1, ?2, ?2 || ?3, ?3, 't')",
        )
        .bind(tvdb)
        .bind(title)
        .bind(year)
        .execute(&self.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn episode(&self, show: i64, season: i64, episode: i64, file: i64) -> i64 {
        sqlx::query("INSERT INTO episodes (show_id, season, episode, file_id) VALUES (?, ?, ?, ?)")
            .bind(show)
            .bind(season)
            .bind(episode)
            .bind(file)
            .execute(&self.pool)
            .await
            .unwrap()
            .last_insert_rowid()
    }

    /// `kind id completed position` of every row of `sub`.
    async fn state(&self, sub: &str) -> Vec<(String, i64, i64, i64)> {
        sqlx::query_as(
            "SELECT media_kind, media_id, completed, position_secs FROM media_watch_state \
             WHERE sub = ? ORDER BY media_kind, media_id",
        )
        .bind(sub)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    /// Everything an import may write, for "nothing changed" checks.
    async fn dump(&self) -> String {
        let mut out = String::new();
        for sql in [
            "SELECT group_concat(sub || media_kind || media_id || '|' || position_secs || '|' || \
             watched_at || completed || coalesce(duration_secs, '-'), char(10)) \
             FROM (SELECT * FROM media_watch_state ORDER BY 1, 2, 3)",
            "SELECT group_concat(id || sub || name || created_at || updated_at, char(10)) FROM collections",
            "SELECT group_concat(collection_id || media_kind || media_id || added_at, char(10)) \
             FROM (SELECT * FROM collection_items ORDER BY added_at)",
            "SELECT group_concat(scope || media_kind || media_id || seen_at, char(10)) FROM plex_import_seen",
        ] {
            let text: Option<String> = sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap();
            out += &text.unwrap_or_default();
            out += "\n--\n";
        }
        out
    }

    async fn library(&self) -> matching::Library {
        let mut conn = self.pool.acquire().await.unwrap();
        matching::Library::load(&mut conn).await.unwrap()
    }

    async fn import(&self, plex: &PlexLibrary, account: i64, sub: &str) -> (History, WatchChanges) {
        self.import_with(plex, account, sub, &opts()).await
    }

    async fn import_with(
        &self,
        plex: &PlexLibrary,
        account: i64,
        sub: &str,
        opts: &Options,
    ) -> (History, WatchChanges) {
        let library = self.library().await;
        let matcher = Matcher::new(plex, &library);
        let h = history(plex, &matcher, account);
        let mut conn = self.pool.acquire().await.unwrap();
        let before = preview_watch(&mut conn, sub, &h, opts).await.unwrap();
        let sum = apply_watch(&mut conn, sub, &h, &library.durations, opts)
            .await
            .unwrap();
        assert_eq!(before, sum, "the dry run promised what the import did");
        (h, sum)
    }

    async fn collect(&self, plex: &PlexLibrary) -> (Vec<Matched>, Vec<CollectionChange>) {
        let library = self.library().await;
        let matcher = Matcher::new(plex, &library);
        let matched = collections(plex, &matcher);
        let mut conn = self.pool.acquire().await.unwrap();
        let before = preview_collections(&mut conn, &matched).await.unwrap();
        let done = apply_collections(&mut conn, "local:owner", &matched, now())
            .await
            .unwrap();
        assert_eq!(before, done);
        (matched, done)
    }

    /// Titles of a collection in the order the app shows them.
    async fn shown(&self, name: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT COALESCE(m.title, s.title) FROM collections c \
             JOIN collection_items i ON i.collection_id = c.id \
             LEFT JOIN movies m ON i.media_kind = 'movie' AND m.id = i.media_id \
             LEFT JOIN shows s ON i.media_kind = 'show' AND s.id = i.media_id \
             WHERE c.name = ? ORDER BY i.added_at",
        )
        .bind(name)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

async fn plex_in(dir: &Path) -> PlexDb {
    PlexDb::create(&dir.join("plex"), "/data/films", "/data/tv").await
}

/// Close the made-up database and read it back as the import does.
async fn read(db: PlexDb) -> PlexLibrary {
    let path = db.close().await;
    let work = path.parent().unwrap().parent().unwrap();
    source::read(&path, work).await.unwrap()
}

fn missed(h: &History) -> Vec<(Miss, Vec<String>)> {
    h.misses
        .iter()
        .map(|(m, l)| (m.clone(), l.iter().map(|l| l.title.clone()).collect()))
        .collect()
}

#[test]
fn guids_of_both_agent_generations_and_the_ones_that_say_nothing() {
    use source::{Guid, Id, parse_guid};
    let id = |g: &str| parse_guid(g).map(|g| g.id);
    assert_eq!(
        id("com.plexapp.agents.imdb://tt0111161?lang=en"),
        Some(Id::Imdb("tt0111161".into()))
    );
    assert_eq!(id("tmdb://278"), Some(Id::Tmdb(278)));
    assert_eq!(
        id("com.plexapp.agents.themoviedb://278?lang=en"),
        Some(Id::Tmdb(278))
    );
    assert_eq!(
        parse_guid("com.plexapp.agents.thetvdb://121361/0/3?lang=en"),
        Some(Guid {
            id: Id::Tvdb(121_361),
            episode: Some((0, 3)),
            dvd_order: false
        })
    );
    assert_eq!(
        id("com.plexapp.agents.hama://tvdb-79824/1/2?lang=en"),
        Some(Id::Tvdb(79_824))
    );
    for nothing in [
        "plex://movie/5d776825880197001ec90fbd",
        "local://123",
        "com.plexapp.agents.none://0123abc?lang=xn",
        "com.plexapp.agents.hama://anidb-23/1/2",
        "com.plexapp.agents.imdb://nm0000123",
        "tmdb://0",
        "",
    ] {
        assert_eq!(parse_guid(nothing), None, "{nothing}");
    }
}

#[tokio::test]
async fn films_match_by_id_then_file_then_title_and_year_and_say_why_not() {
    let tmp = tempfile::tempdir().unwrap();
    let e = Emerald::new().await;
    let by_new = e
        .movie(Some(1), "Übersetzt", Some(2001), "/media/a/1.mkv")
        .await;
    let by_old = e.movie(None, "Other Name", None, "/media/a/2.mkv").await;
    e.sql("UPDATE movies SET imdb_id = 'tt0000002' WHERE id = 2")
        .await;
    let by_path = e
        .movie(None, "Scanned Name", None, "/media/Movies/Up (2009)/Up.mkv")
        .await;
    let by_size = e
        .movie(None, "By Size", None, "/media/x/odd name.mkv")
        .await;
    e.sql("UPDATE media_files SET size_bytes = 777 WHERE path LIKE '%odd name%'")
        .await;
    let by_title = e
        .movie(Some(5), "Amélie & Co.", Some(2001), "/media/a/5.mkv")
        .await;
    e.movie(None, "Twin", Some(2010), "/media/a/6.mkv").await;
    e.movie(None, "Twin", Some(2010), "/media/b/6.mkv").await;
    e.movie(None, "Remake", Some(1999), "/media/a/7.mkv").await;
    e.movie(Some(80), "Namesake", Some(2012), "/media/a/8.mkv")
        .await;
    e.movie(Some(90), "Id Says This", Some(2013), "/media/a/9.mkv")
        .await;
    e.movie(
        Some(91),
        "File Says This",
        Some(2014),
        "/media/Movies/F (1)/f.mkv",
    )
    .await;

    let mut p = plex_in(tmp.path()).await;
    let new = |guid, title, year: i64| New {
        guid,
        title,
        year: Some(year),
        ..New::default()
    };
    p.movie(New {
        ids: &["imdb://tt0000001", "tmdb://1"],
        ..new("plex://movie/1", "Translated", 2001)
    })
    .await;
    p.movie(new(
        "com.plexapp.agents.imdb://tt0000002?lang=en",
        "Two",
        2002,
    ))
    .await;
    p.movie(New {
        file: Some(("/data/films/Up (2009)/Up.mkv", 5)),
        ..new("local://3", "Up", 2009)
    })
    .await;
    p.movie(New {
        file: Some(("/data/films/Moved (2003)/odd name.mkv", 777)),
        ..new("local://4", "Moved", 2003)
    })
    .await;
    p.movie(new("plex://movie/5", "Amelie and Co", 2001)).await;
    p.movie(new("local://6", "Twin", 2010)).await;
    p.movie(new("local://7", "Remake", 2021)).await;
    p.movie(New {
        ids: &["tmdb://81"],
        ..new("plex://movie/8", "Namesake", 2012)
    })
    .await;
    p.movie(New {
        ids: &["tmdb://90"],
        file: Some(("/data/films/F (1)/f.mkv", 5)),
        ..new("plex://movie/9", "Two Minds", 2013)
    })
    .await;
    p.movie(new("local://10", "Never Had It", 2020)).await;
    for guid in [
        "plex://movie/1",
        "com.plexapp.agents.imdb://tt0000002?lang=en",
        "local://3",
        "local://4",
        "plex://movie/5",
        "local://6",
        "local://7",
        "plex://movie/8",
        "plex://movie/9",
        "local://10",
    ] {
        p.seen(1, guid, 1, 0, ago(300)).await;
    }
    let plex = read(p).await;
    let (h, sum) = e.import(&plex, 1, "local:owner").await;
    assert_eq!((h.titles, h.by_id, h.by_file, h.by_title), (10, 2, 2, 1));
    assert_eq!(sum.watched, 5);
    let ids: Vec<i64> = e.state("local:owner").await.iter().map(|r| r.1).collect();
    assert_eq!(ids, [by_new, by_old, by_path, by_size, by_title]);
    assert_eq!(
        missed(&h),
        [
            (Miss::NotHere, vec!["Never Had It".to_string()]),
            (Miss::YearUnsure, vec!["Remake".into()]),
            (Miss::OtherId, vec!["Namesake".into()]),
            (Miss::Several, vec!["Twin".into()]),
            (Miss::Disagree, vec!["Two Minds".into()]),
        ]
    );
}

#[tokio::test]
async fn episodes_double_episodes_specials_and_shows_numbered_differently() {
    let tmp = tempfile::tempdir().unwrap();
    let e = Emerald::new().await;
    let mut p = plex_in(tmp.path()).await;
    // The same id in both, nothing in common on disk; S01E02+E03 is one file.
    let loki = e.show(Some(362_472), "Loki", Some(2021)).await;
    let single = e.file("/media/elsewhere/loki1.mkv", 1).await;
    let double = e.file("/media/elsewhere/loki23.mkv", 1).await;
    let special = e.file("/media/elsewhere/loki0.mkv", 1).await;
    let e1 = e.episode(loki, 1, 1, single).await;
    let e2 = e.episode(loki, 1, 2, double).await;
    let e3 = e.episode(loki, 1, 3, double).await;
    let s0 = e.episode(loki, 0, 1, special).await;
    let show = p
        .show(New {
            guid: "plex://show/loki",
            ids: &["tvdb://362472", "tmdb://84958"],
            title: "Loki",
            year: Some(2021),
            ..New::default()
        })
        .await;
    let s1 = p.season(show, 1).await;
    let specials = p.season(show, 0).await;
    let ep = |guid, file| New {
        guid,
        file: Some((file, 9)),
        ..New::default()
    };
    // An episode's own ids must not be taken for a show's.
    p.episode(
        s1,
        1,
        New {
            ids: &["tvdb://1"],
            ..ep("plex://episode/1", "/data/tv/Loki/Season 1/a.mkv")
        },
    )
    .await;
    // Plex holds the double file as two episodes; only the first was seen.
    p.episode(
        s1,
        2,
        ep("plex://episode/2", "/data/tv/Loki/Season 1/bc.mkv"),
    )
    .await;
    p.episode(
        s1,
        3,
        ep("plex://episode/3", "/data/tv/Loki/Season 1/bc.mkv"),
    )
    .await;
    p.episode(
        specials,
        1,
        ep("plex://episode/s", "/data/tv/Loki/Specials/s.mkv"),
    )
    .await;
    p.episode(
        s1,
        9,
        ep("plex://episode/9", "/data/tv/Loki/Season 1/z.mkv"),
    )
    .await;
    for guid in ["1", "2", "s", "9"] {
        p.seen(1, &format!("plex://episode/{guid}"), 1, 0, ago(3))
            .await;
    }

    // An old-agent show found by its files; Plex has a double episode as one
    // title, so seeing it is seeing both.
    let duo = e.show(None, "Duo", None).await;
    let f = e.file("/media/tv/Duo/Season 1/Duo.S01E01E02.mkv", 1).await;
    let d1 = e.episode(duo, 1, 1, f).await;
    let d2 = e.episode(duo, 1, 2, f).await;
    let show = p
        .show(New {
            guid: "com.plexapp.agents.thetvdb://555?lang=en",
            title: "Duo (UK)",
            ..New::default()
        })
        .await;
    let season = p.season(show, 1).await;
    let guid = "com.plexapp.agents.thetvdb://555/1/1?lang=en";
    p.episode(
        season,
        1,
        ep(guid, "/data/tv/Duo/Season 1/Duo.S01E01E02.mkv"),
    )
    .await;
    p.seen(1, guid, 2, 0, ago(3)).await;

    // Numbered differently: the file decides, and a bare number is refused.
    let anime = e.show(Some(777), "Anime", Some(1999)).await;
    let f = e.file("/media/tv/Anime/Season 2/Anime 30.mkv", 1).await;
    let a30 = e.episode(anime, 2, 4, f).await;
    let f = e.file("/media/other/x.mkv", 1).await;
    e.episode(anime, 1, 31, f).await;
    let show = p
        .show(New {
            guid: "com.plexapp.agents.thetvdb://777?lang=en",
            title: "Anime",
            ..New::default()
        })
        .await;
    let season = p.season(show, 1).await;
    p.episode(
        season,
        30,
        ep("anime-30", "/data/tv/Anime/Season 2/Anime 30.mkv"),
    )
    .await;
    p.episode(
        season,
        31,
        ep("anime-31", "/data/tv/Anime/Season 2/Anime 31.mkv"),
    )
    .await;
    p.seen(1, "anime-30", 1, 0, ago(3)).await;
    p.seen(1, "anime-31", 1, 0, ago(3)).await;

    // Two shows whose episode files are both "Season 1/S01E01.mkv".
    let mine = e.show(None, "Mine", None).await;
    let f = e.file("/media/tv/Mine/Season 1/S01E01.mkv", 1).await;
    e.episode(mine, 1, 1, f).await;
    let show = p
        .show(New {
            guid: "local://theirs",
            title: "Theirs",
            ..New::default()
        })
        .await;
    let season = p.season(show, 1).await;
    p.episode(
        season,
        1,
        ep("local://t1", "/data/tv/Theirs/Season 1/S01E01.mkv"),
    )
    .await;
    p.seen(1, "local://t1", 1, 0, ago(3)).await;

    let plex = read(p).await;
    let (h, _) = e.import(&plex, 1, "local:owner").await;
    let mut want = vec![e1, e2, s0, d1, d2, a30];
    want.sort_unstable();
    let got: Vec<i64> = e.state("local:owner").await.iter().map(|r| r.1).collect();
    assert_eq!(got, want);
    assert!(
        !got.contains(&e3),
        "only one half of the double file was seen"
    );
    assert_eq!(h.repeated, 1);
    assert_eq!(
        missed(&h),
        [
            (Miss::NotHere, vec!["Theirs".to_string()]),
            (Miss::EpisodeNotHere, vec!["Loki".into()]),
            (Miss::Numbering, vec!["Anime".into()]),
        ]
    );
}

#[tokio::test]
async fn the_later_play_wins_and_a_second_run_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let e = Emerald::new().await;
    let mut p = plex_in(tmp.path()).await;
    for n in 1..=11 {
        e.movie(Some(n), &format!("M{n}"), None, &format!("/media/{n}.mkv"))
            .await;
        let guid = format!("com.plexapp.agents.themoviedb://{n}?lang=en");
        let title = format!("P{n}");
        p.movie(New {
            guid: &guid,
            title: &title,
            ..New::default()
        })
        .await;
    }
    let g = |n: i64| format!("com.plexapp.agents.themoviedb://{n}?lang=en");
    let at = |days: i64| iso(DateTime::from_timestamp(ago(days).unwrap(), 0).unwrap());
    let row = |n: i64, pos: i64, done: i64, at: String| {
        format!(
            "INSERT INTO media_watch_state VALUES ('u', 'movie', {n}, {pos}, 3600, '{at}', {done});"
        )
    };
    p.seen(1, &g(1), 3, 0, ago(400)).await; // watched long ago
    p.seen(1, &g(2), 0, 1200, ago(5)).await; // half-played lately
    p.seen(1, &g(3), 0, 1200, ago(200)).await; // half-played and left
    p.seen(1, &g(4), 1, 0, ago(9)).await; // Emerald is newer: half-played
    e.sql(&row(4, 60, 0, at(2))).await;
    p.seen(1, &g(5), 1, 0, ago(2)).await; // Plex is newer: finished
    e.sql(&row(5, 60, 0, at(9))).await;
    p.seen(1, &g(6), 0, 1200, ago(2)).await; // finished here, begun again there
    e.sql(&row(6, 0, 1, at(9))).await;
    p.seen(1, &g(7), 1, 900, ago(2)).await; // watched, now watching again
    p.seen(1, &g(8), 1, 0, None).await; // no date at all
    p.seen(1, &g(9), 1, 0, None).await; // no date, but in the history
    p.sql(&format!(
        "INSERT INTO metadata_item_views (account_id, guid, metadata_type, viewed_at) \
         VALUES (1, '{0}', 1, {1}), (1, '{0}', 1, {2});",
        g(9),
        ago(50).unwrap(),
        ago(40).unwrap()
    ))
    .await;
    p.seen(1, &g(10), 1, 0, ago(-30)).await; // Plex's clock was ahead
    p.seen(1, &g(11), 0, 0, ago(1)).await; // marked unwatched: no state
    let plex = read(p).await;

    let (h, sum) = e.import(&plex, 1, "u").await;
    assert_eq!(
        (h.titles, h.repeated, h.rewatching, h.undated),
        (10, 1, 1, 1)
    );
    assert_eq!(
        (sum.watched, sum.resume, sum.kept, sum.old_positions),
        (6, 1, 2, 1)
    );
    let rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "SELECT media_id, completed, position_secs, watched_at FROM media_watch_state ORDER BY 1",
    )
    .fetch_all(&e.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            (1, 1, 0, at(400)),
            (2, 0, 1200, at(5)),
            (4, 0, 60, at(2)),
            (5, 1, 0, at(2)),
            (6, 1, 0, at(9)),
            (7, 1, 0, at(2)),
            (8, 1, 0, "2017-07-14T02:40:00+00:00".into()),
            (9, 1, 0, at(40)),
            (10, 1, 0, at(0)),
        ]
    );

    let before = e.dump().await;
    let (_, again) = e.import(&plex, 1, "u").await;
    assert_eq!(again.writes(), 0);
    assert_eq!(e.dump().await, before, "the second run changed something");

    // Marked unwatched here since: a third run leaves it so.
    e.sql("DELETE FROM media_watch_state WHERE media_id = 1")
        .await;
    let (_, third) = e.import(&plex, 1, "u").await;
    assert_eq!(third.writes(), 0);
    assert!(!e.state("u").await.iter().any(|r| r.1 == 1));

    // Old positions come only when asked for.
    let all = Options {
        old_positions: true,
        ..opts()
    };
    let (_, more) = e.import_with(&plex, 1, "u", &all).await;
    assert_eq!((more.watched, more.resume), (0, 1));

    // A new play in Plex is news, even of a title unwatched here.
    let mut later = plex;
    for s in &mut later.settings {
        if s.guid == g(1) {
            s.at = ago(1);
        }
    }
    let (_, news) = e.import(&later, 1, "u").await;
    assert_eq!(news.watched, 1);
}

#[tokio::test]
async fn each_account_keeps_its_own_history_and_a_failed_import_writes_none_of_it() {
    let tmp = tempfile::tempdir().unwrap();
    let e = Emerald::new().await;
    let mut p = plex_in(tmp.path()).await;
    for n in 1..=3 {
        e.movie(Some(n), &format!("M{n}"), None, &format!("/media/{n}.mkv"))
            .await;
        let guid = format!("com.plexapp.agents.themoviedb://{n}?lang=en");
        p.movie(New {
            guid: &guid,
            title: "x",
            ..New::default()
        })
        .await;
        p.seen(if n == 2 { 7001 } else { 1 }, &guid, 1, 0, ago(n))
            .await;
    }
    // A song counts for nobody.
    p.sql("INSERT INTO metadata_items (metadata_type, guid, title) VALUES (10, 'plex://track/1', 'Song')")
        .await;
    p.seen(7001, "plex://track/1", 40, 0, ago(1)).await;
    let plex = read(p).await;
    assert_eq!(
        accounts(&plex),
        [(1, "robin".to_string(), 2), (7001, "kim".into(), 1)]
    );

    // The second of the owner's two rows fails: neither is kept.
    e.sql(
        "CREATE TRIGGER t BEFORE INSERT ON media_watch_state WHEN NEW.media_id = 3 \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END",
    )
    .await;
    let library = e.library().await;
    let matcher = Matcher::new(&plex, &library);
    let h = history(&plex, &matcher, 1);
    let before = e.dump().await;
    {
        let mut conn = e.pool.acquire().await.unwrap();
        let failed = apply_watch(&mut conn, "u", &h, &library.durations, &opts()).await;
        assert!(failed.is_err());
    }
    assert_eq!(e.dump().await, before);
    e.sql("DROP TRIGGER t").await;

    e.import(&plex, 1, "local:owner").await;
    e.import(&plex, 7001, "local:kim").await;
    let ids = |rows: Vec<(String, i64, i64, i64)>| rows.iter().map(|r| r.1).collect::<Vec<_>>();
    assert_eq!(ids(e.state("local:owner").await), [1, 3]);
    assert_eq!(ids(e.state("local:kim").await), [2]);
}

#[tokio::test]
async fn collections_keep_plexs_order_and_what_was_changed_here_since() {
    let tmp = tempfile::tempdir().unwrap();
    let e = Emerald::new().await;
    let mut p = plex_in(tmp.path()).await;
    let mut ids = Vec::new();
    for (n, title, released) in [(1, "Beta", 300), (2, "Alpha", 200), (3, "Gamma", 100)] {
        e.movie(Some(n), title, None, &format!("/media/{n}.mkv"))
            .await;
        let guid = format!("com.plexapp.agents.themoviedb://{n}?lang=en");
        let id = p
            .movie(New {
                guid: &guid,
                title,
                ..New::default()
            })
            .await;
        p.sql(&format!(
            "UPDATE metadata_items SET originally_available_at = {released} WHERE id = {id}"
        ))
        .await;
        ids.push(id);
    }
    e.show(Some(9), "Series", None).await;
    let show = p
        .show(New {
            guid: "com.plexapp.agents.thetvdb://9?lang=en",
            title: "Series",
            ..New::default()
        })
        .await;
    let season = p.season(show, 1).await;
    let gone = p
        .movie(New {
            guid: "local://gone",
            title: "Not Here",
            year: Some(2000),
            ..New::default()
        })
        .await;
    let all = [(ids[0], 1), (ids[1], 3), (ids[2], 2)];
    p.collection(1, "Release", "", &all).await;
    p.collection(1, "Letters", r#"{"pv:collectionSort":"1"}"#, &all)
        .await;
    p.collection(1, "Hand", "pv%3AcollectionSort=2", &all).await;
    p.collection(1, "Mixed", "", &[(ids[0], 1), (gone, 2)])
        .await;
    p.collection(2, "Mixed", "", &[(show, 1), (season, 2)])
        .await;
    p.collection(1, "Smart", "", &[]).await;
    p.collection(1, "marvel", "", &[(ids[0], 1), (ids[1], 2)])
        .await;
    p.collection(1, "Nothing Here", "", &[(gone, 1)]).await;
    // Kim made this one by hand, with a title already in it.
    e.sql(
        "INSERT INTO collections VALUES (50, 'local:kim', 'Marvel', 't', 't'); \
         INSERT INTO collection_items VALUES (50, 'movie', 1, '2020-01-01T00:00:00+00:00');",
    )
    .await;
    let plex = read(p).await;

    let (matched, done) = e.collect(&plex).await;
    assert_eq!(e.shown("Release").await, ["Gamma", "Alpha", "Beta"]);
    assert_eq!(e.shown("Letters").await, ["Alpha", "Beta", "Gamma"]);
    assert_eq!(e.shown("Hand").await, ["Beta", "Gamma", "Alpha"]);
    assert_eq!(e.shown("Mixed").await, ["Beta", "Series"]);
    assert_eq!(e.shown("Marvel").await, ["Beta", "Alpha"]);
    let owners: Vec<(String, String)> =
        sqlx::query_as("SELECT name, sub FROM collections ORDER BY name")
            .fetch_all(&e.pool)
            .await
            .unwrap();
    let owners: Vec<_> = owners
        .iter()
        .map(|(n, s)| (n.as_str(), s.as_str()))
        .collect();
    assert_eq!(
        owners,
        [
            ("Hand", "local:owner"),
            ("Letters", "local:owner"),
            ("Marvel", "local:kim"),
            ("Mixed", "local:owner"),
            ("Release", "local:owner"),
        ]
    );
    assert_eq!(done.iter().filter(|c| c.made).count(), 4);
    let mixed = matched.iter().find(|m| m.name == "Mixed").unwrap();
    assert_eq!((mixed.titles, mixed.found()), (4, 2));
    assert_eq!(
        mixed.misses.keys().collect::<Vec<_>>(),
        [&Miss::NotHere, &Miss::NotCollectable]
    );

    let before = e.dump().await;
    e.collect(&plex).await;
    assert_eq!(e.dump().await, before, "the second run changed something");

    // A title taken out, and a whole collection deleted, stay that way.
    e.sql(
        "DELETE FROM collection_items WHERE collection_id = 50 AND media_id = 2; \
         DELETE FROM collection_items WHERE collection_id = \
           (SELECT id FROM collections WHERE name = 'Hand'); \
         DELETE FROM collections WHERE name = 'Hand';",
    )
    .await;
    let before = e.dump().await;
    let (_, done) = e.collect(&plex).await;
    assert_eq!(e.dump().await, before);
    assert!(done.iter().find(|c| c.name == "Hand").unwrap().gone_here);
}

#[tokio::test]
async fn a_title_plex_no_longer_lists_is_known_by_its_guid_or_its_history_line() {
    let tmp = tempfile::tempdir().unwrap();
    let e = Emerald::new().await;
    let film = e
        .movie(None, "Deleted Film", Some(2005), "/media/1.mkv")
        .await;
    let show = e.show(Some(42), "Deleted Show", Some(2005)).await;
    let f = e.file("/media/e.mkv", 1).await;
    let ep = e.episode(show, 2, 3, f).await;
    let mut p = plex_in(tmp.path()).await;
    p.sql(&format!(
        "INSERT INTO metadata_item_views (account_id, guid, metadata_type, title, \
         originally_available_at, viewed_at) \
         VALUES (1, 'plex://movie/x', 1, 'Deleted Film', 1120000000, {});",
        ago(9).unwrap()
    ))
    .await;
    p.seen(1, "plex://movie/x", 1, 0, ago(9)).await;
    p.seen(
        1,
        "com.plexapp.agents.thetvdb://42/2/3?lang=en",
        1,
        0,
        ago(9),
    )
    .await;
    p.seen(1, "plex://episode/unknown", 1, 0, ago(9)).await;
    let plex = read(p).await;
    let (h, _) = e.import(&plex, 1, "u").await;
    assert_eq!((h.titles, h.found()), (3, 2));
    let got: Vec<(String, i64)> = e.state("u").await.into_iter().map(|r| (r.0, r.1)).collect();
    assert_eq!(got, [("episode".to_string(), ep), ("movie".into(), film)]);
    assert_eq!(h.misses.keys().collect::<Vec<_>>(), [&Miss::Forgotten]);
}

/// Name, length and bytes of every file in a folder.
fn files_in(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    out.sort();
    out
}

#[tokio::test]
async fn a_live_wal_database_is_read_whole_and_left_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let mut p = plex_in(tmp.path()).await;
    p.sql("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA wal_autocheckpoint = 0;")
        .await;
    // Only in the log; the writer stays connected, in the middle of another
    // write the import must not see (or wait for).
    p.movie(New {
        guid: "local://1",
        title: "In The Log",
        ..New::default()
    })
    .await;
    p.seen(1, "local://1", 1, 0, ago(1)).await;
    p.sql("BEGIN IMMEDIATE; INSERT INTO accounts (id, name) VALUES (9, 'uncommitted');")
        .await;
    let dir = p.path.parent().unwrap().to_path_buf();
    let before = files_in(&dir);
    assert!(
        before
            .iter()
            .any(|(n, b)| n.ends_with("-wal") && !b.is_empty())
    );

    let plex = source::read(&p.path, tmp.path()).await.unwrap();
    assert_eq!(plex.items.len(), 1);
    assert_eq!(plex.settings.len(), 1);
    assert!(!plex.accounts.contains_key(&9));
    assert!(files_in(&dir) == before, "Plex's folder changed");
    p.sql("COMMIT").await;

    // A folder nothing can be written to works too, and no copy stays behind.
    let left: Vec<String> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, ["plex"]);
}

#[tokio::test]
async fn damaged_or_wrong_files_are_refused_in_words() {
    let tmp = tempfile::tempdir().unwrap();
    let mut p = plex_in(tmp.path()).await;
    p.sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000) \
         INSERT INTO metadata_items (metadata_type, guid, title) \
         SELECT 1, 'local://' || i, 'Film ' || i FROM n; \
         INSERT INTO metadata_item_settings (account_id, guid, view_count, last_viewed_at) \
         SELECT 1, guid, 1, 1700000000 FROM metadata_items; PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .await;
    let path = p.close().await;
    let good = std::fs::read(&path).unwrap();
    let bad = tmp.path().join("bad.db");
    let refuse = async |bytes: &[u8]| {
        std::fs::write(&bad, bytes).unwrap();
        source::read(&bad, tmp.path()).await.unwrap_err()
    };

    let cut = refuse(&good[..good.len() / 2]).await;
    assert!(
        cut.contains("damaged or incomplete") && cut.contains("backups"),
        "{cut}"
    );
    let mut scribbled = good.clone();
    for page in 5..scribbled.len() / 4096 {
        scribbled[page * 4096..page * 4096 + 64].fill(0xA5);
    }
    let broken = refuse(&scribbled).await;
    assert!(broken.contains("damaged or incomplete"), "{broken}");
    for junk in [&b""[..], b"hello, not a database at all"] {
        let e = refuse(junk).await;
        assert!(e.contains("is not a Plex library database"), "{e}");
    }
    // A database, but another program's.
    let other = tmp.path().join("other.db");
    Db::connect(other.to_str().unwrap())
        .await
        .unwrap()
        .pool
        .close()
        .await;
    let e = source::read(&other, tmp.path()).await.unwrap_err();
    assert!(e.contains("no metadata_items.guid"), "{e}");
}

#[tokio::test]
async fn a_database_from_years_ago_has_fewer_columns_and_written_out_dates() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = "
        CREATE TABLE accounts (id INTEGER PRIMARY KEY, name varchar(255));
        CREATE TABLE section_locations (id INTEGER PRIMARY KEY, library_section_id integer, root_path varchar(255));
        CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, library_section_id integer, parent_id integer,
          metadata_type integer, guid varchar(255), title varchar(255), title_sort varchar(255), \"index\" integer,
          year integer, added_at datetime);
        CREATE TABLE metadata_item_settings (id INTEGER PRIMARY KEY, account_id integer, guid varchar(255),
          view_offset integer, view_count integer, last_viewed_at datetime);
        CREATE TABLE media_items (id INTEGER PRIMARY KEY, library_section_id integer, metadata_item_id integer);
        CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id integer, file varchar(255), size integer(8));";
    let mut p = PlexDb::with_schema(&tmp.path().join("plex"), schema, "/f", "/t").await;
    p.sql(
        "INSERT INTO metadata_items (metadata_type, guid, title) \
         VALUES (1, 'com.plexapp.agents.imdb://tt0000007?lang=en', 'Old'); \
         INSERT INTO metadata_item_settings (account_id, guid, view_count, last_viewed_at) \
         VALUES (1, 'com.plexapp.agents.imdb://tt0000007?lang=en', 1, '2014-03-09 21:04:11');",
    )
    .await;
    let path = p.path.clone();
    p.conn.close().await.unwrap();
    let plex = source::read(&path, tmp.path()).await.unwrap();
    let e = Emerald::new().await;
    e.movie(None, "Old", None, "/media/o.mkv").await;
    e.sql("UPDATE movies SET imdb_id = 'tt0000007'").await;
    e.import(&plex, 1, "u").await;
    let at: String = sqlx::query_scalar("SELECT watched_at FROM media_watch_state")
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(at, "2014-03-09T21:04:11+00:00");
    assert!(collections(&plex, &Matcher::new(&plex, &e.library().await)).is_empty());
}

#[test]
fn the_database_is_found_in_every_known_layout() {
    use source::{DB_NAME, find_db};
    for layout in [
        // Linux package, the container images' /config, Unraid
        "Library/Application Support/Plex Media Server/Plug-in Support/Databases",
        // macOS and Windows: the folder itself
        "Plug-in Support/Databases",
        // Synology (new, old), QNAP, FreeBSD
        "AppData/Plex Media Server/Plug-in Support/Databases",
        "Plex/Library/Application Support/Plex Media Server/Plug-in Support/Databases",
        "Library/Plex Media Server/Plug-in Support/Databases",
        "Plex Media Server/Plug-in Support/Databases",
        "Databases",
        "",
        // One nobody listed
        "apps/plex/data/config/Databases",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(layout);
        std::fs::create_dir_all(&dir).unwrap();
        // Plex's dated backups and its other database sit beside the real one.
        for name in [
            DB_NAME.to_string(),
            format!("{DB_NAME}-2026-10-01"),
            "com.plexapp.plugins.library.blobs.db".into(),
        ] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        assert_eq!(find_db(tmp.path()).unwrap(), dir.join(DB_NAME), "{layout}");
    }
    let tmp = tempfile::tempdir().unwrap();
    assert!(
        find_db(tmp.path())
            .unwrap_err()
            .contains("no Plex database under")
    );
    assert!(
        find_db(&tmp.path().join("nope"))
            .unwrap_err()
            .contains("cannot read")
    );
    for one in ["a", "b"] {
        std::fs::create_dir_all(tmp.path().join(one)).unwrap();
        std::fs::write(tmp.path().join(one).join(DB_NAME), b"x").unwrap();
    }
    assert!(find_db(tmp.path()).unwrap_err().contains("more than one"));
}

#[test]
fn paths_compare_across_mounts_and_systems() {
    use source::path_parts;
    assert_eq!(
        path_parts(r"D:\Media\Movies\Up (2009)\Up.mkv")[2..],
        path_parts("/media/movies/Up (2009)/Up.mkv")[1..]
    );
    // macOS stores names decomposed.
    assert_eq!(
        path_parts("/a/Ame\u{301}lie.mkv"),
        path_parts("/a/Amélie.mkv")
    );
    // A backslash is a legal character of a unix file name.
    assert_eq!(path_parts(r"/a/b\c"), ["a", r"b\c"]);
}

#[tokio::test]
async fn twenty_thousand_titles_take_seconds() {
    let tmp = tempfile::tempdir().unwrap();
    let e = Emerald::new().await;
    e.sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
         INSERT INTO media_files (id, path, size_bytes, mtime, audio_tracks_json, subtitle_tracks_json, scanned_at)
         SELECT i, CASE WHEN i <= 4000 THEN '/media/Movies/Film ' || i || '/f.mkv'
           ELSE '/media/tv/Show ' || (i % 160) || '/Season 1/e' || i || '.mkv' END, i, 't', '[]', '[]', 't' FROM n;
         INSERT INTO movies (id, tmdb_id, title, year, added_at, file_id)
         SELECT id, CASE WHEN id % 2 THEN id END, 'Film ' || id, 2000, 't', id FROM media_files WHERE id <= 4000;
         INSERT INTO shows (id, tvdb_id, title, norm_title, added_at)
         SELECT id, id, 'Show ' || id, 'show ' || id, 't' FROM media_files WHERE id <= 160;
         INSERT INTO episodes (show_id, season, episode, file_id)
         SELECT CASE id % 160 WHEN 0 THEN 160 ELSE id % 160 END, 1, id, id FROM media_files WHERE id > 4000;",
    )
    .await;
    let mut p = plex_in(tmp.path()).await;
    p.sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
         INSERT INTO metadata_items (id, library_section_id, metadata_type, parent_id, \"index\", guid, title, year)
         SELECT i, CASE WHEN i <= 4000 THEN 1 ELSE 2 END, CASE WHEN i <= 4000 THEN 1 ELSE 4 END,
           CASE WHEN i > 4000 THEN 40000 + i % 160 END, i, 'plex://x/' || i, 'Film ' || i, 2000 FROM n;
         INSERT INTO metadata_items (id, library_section_id, metadata_type, guid, title)
         SELECT 30000 + i, 2, 2, 'com.plexapp.agents.thetvdb://' || CASE i WHEN 0 THEN 160 ELSE i END, 'S'
         FROM (SELECT id - 1 AS i FROM metadata_items WHERE id <= 160);
         INSERT INTO metadata_items (id, library_section_id, metadata_type, parent_id, \"index\", guid)
         SELECT id + 10000, 2, 3, id, 1, 'season' || id FROM metadata_items WHERE metadata_type = 2;
         INSERT INTO media_items (id, metadata_item_id) SELECT id, id FROM metadata_items WHERE id <= 20000;
         INSERT INTO media_parts (media_item_id, size, file)
         SELECT id, id, CASE WHEN id <= 4000 THEN '/data/films/Film ' || id || '/f.mkv'
           ELSE '/data/tv/Show ' || (id % 160) || '/Season 1/e' || id || '.mkv' END
         FROM metadata_items WHERE id <= 20000;
         INSERT INTO metadata_item_settings (account_id, guid, view_count, last_viewed_at)
         SELECT 1, guid, 1, 1700000000 + id FROM metadata_items WHERE id <= 20000;",
    )
    .await;
    let path = p.close().await;
    let started = std::time::Instant::now();
    let plex = source::read(&path, tmp.path()).await.unwrap();
    let (h, sum) = e.import(&plex, 1, "u").await;
    let took = started.elapsed();
    println!("20,000 titles read, matched and written in {took:?} (unoptimized build)");
    assert_eq!(
        (h.found(), sum.watched),
        (20_000, 20_000),
        "{:?}",
        h.misses.keys()
    );
    // Seconds on a busy laptop; a quadratic match would take many minutes.
    assert!(took.as_secs() < 60, "{took:?}");
}

/// The owner's cron scripts and this import on the same made-up library.
/// `/data/media` and `/media` are the only mounts the watch script knows.
#[cfg(unix)]
#[tokio::test]
async fn compared_with_the_owners_scripts() {
    use std::process::Command;
    let sqlite = Command::new("sqlite3").arg("--version").output();
    let sqlite = sqlite.expect("the scripts need sqlite3 on PATH");
    println!("sqlite3 {}", String::from_utf8_lossy(&sqlite.stdout));
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let media = dir.join("media.db");
    let db = Db::connect(media.to_str().unwrap()).await.unwrap();
    let e = Emerald { pool: db.pool };
    let mut p = PlexDb::create(&dir.join("plex"), "/data/media/Movies", "/data/media/tv").await;
    let recent = Utc::now().timestamp() - 5 * DAY;

    // 1: same file. 2: same film by id, replaced by another file since.
    // 3: no file and no id in common, same title and year. 4: only in Plex.
    e.movie(None, "One", Some(2001), "/media/Movies/One (2001)/one.mkv")
        .await;
    e.movie(
        Some(2),
        "Two",
        Some(2002),
        "/media/Movies/Two (2002)/two.2160p.mkv",
    )
    .await;
    e.movie(
        None,
        "Three",
        Some(2003),
        "/media/Movies/Three (2003)/three.new.mkv",
    )
    .await;
    let mut films = Vec::new();
    for (n, title) in [(1, "One"), (2, "Two"), (3, "Three"), (4, "Four")] {
        let guid = format!("com.plexapp.agents.themoviedb://{n}?lang=en");
        let file = format!(
            "/data/media/Movies/{title} (200{n})/{}.mkv",
            title.to_lowercase()
        );
        films.push(
            p.movie(New {
                guid: &guid,
                title,
                year: Some(2000 + n),
                file: Some((&file, 10 + n)),
                ..New::default()
            })
            .await,
        );
        p.seen(7001, &guid, 1, 0, Some(recent)).await;
    }
    // Two episodes in one file; only the first was watched in Plex.
    let show = e.show(None, "Duo", None).await;
    let f = e.file("/media/tv/Duo/Season 1/duo.mkv", 1).await;
    let first = e.episode(show, 1, 1, f).await;
    let second = e.episode(show, 1, 2, f).await;
    let duo = p
        .show(New {
            guid: "local://duo",
            title: "Duo",
            ..New::default()
        })
        .await;
    let season = p.season(duo, 1).await;
    for n in 1..=2 {
        let guid = format!("local://duo/{n}");
        p.episode(
            season,
            n,
            New {
                guid: &guid,
                file: Some(("/data/media/tv/Duo/Season 1/duo.mkv", 1)),
                ..New::default()
            },
        )
        .await;
    }
    p.seen(7001, "local://duo/1", 1, 0, Some(recent)).await;
    // Shown by Plex in the order Three, Two, One (its custom order).
    p.collection(
        1,
        "Set",
        r#"{"pv:collectionSort":"2"}"#,
        &[(films[0], 3), (films[1], 2), (films[2], 1), (films[3], 4)],
    )
    .await;
    let plex_db = p.close().await;

    // The new import, on a copy.
    let copy = dir.join("copy.db");
    sqlx::query("VACUUM INTO ?")
        .bind(copy.to_str().unwrap())
        .execute(&e.pool)
        .await
        .unwrap();
    let ours = Emerald {
        pool: Db::connect(copy.to_str().unwrap()).await.unwrap().pool,
    };
    let plex = source::read(&plex_db, dir).await.unwrap();
    let live = Options {
        now: Utc::now(),
        old_positions: false,
    };
    let (h, _) = ours.import_with(&plex, 7001, "local:kim", &live).await;
    ours.collect(&plex).await;

    // The scripts, on the original. Account 7001 is not the Plex owner, so
    // nothing is sent back to a Plex server; a stub answers for docker.
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    let (bin, state) = (dir.join("bin"), dir.join("state"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    for stub in ["docker", "curl", "ssh"] {
        let file = bin.join(stub);
        std::fs::write(&file, "#!/bin/sh\necho true\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(state.join("members"), "local:kim 7001\n").unwrap();
    // The watch script runs only while Plex does, so Plex has its database open.
    // Apple's build of sqlite3 needs that: it will not open a WAL database
    // read-only when there is no -wal file beside it.
    let mut running = SqliteConnectOptions::new()
        .filename(&plex_db)
        .connect()
        .await
        .unwrap();
    sqlx::query("SELECT count(*) FROM accounts")
        .execute(&mut running)
        .await
        .unwrap();
    assert!(dir.join("plex/com.plexapp.plugins.library.db-wal").exists());
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let run = |script: &str, args: &[&str]| {
        let out = Command::new("bash")
            .arg(scripts.join(script))
            .args(args)
            .env("PATH", &path)
            .env("PLEX_SYNC_DIR", &state)
            .env("MEDIA_DB", &media)
            .env("PLEX_DB", &plex_db)
            .env("UNRAID_NOTIFY", "/bin/false")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    };
    let watch = run("import-plex-watch.sh", &["--sync"]);
    let collections = run(
        "import-plex-collections.sh",
        &[
            "--apply",
            plex_db.to_str().unwrap(),
            media.to_str().unwrap(),
            "local:owner",
        ],
    );
    println!("scripts:\n{watch}{collections}");
    running.close().await.unwrap();

    let rows =
        |s: Vec<(String, i64, i64, i64)>| s.into_iter().map(|r| (r.0, r.1)).collect::<Vec<_>>();
    let ep = |n| ("episode".to_string(), n);
    let film = |n| ("movie".to_string(), n);
    // By file only: the replaced film and the retitled one are lost without a
    // word, and the unseen half of the double episode is marked watched.
    assert_eq!(
        rows(e.state("local:kim").await),
        [ep(first), ep(second), film(1)]
    );
    assert_eq!(
        rows(ours.state("local:kim").await),
        [ep(first), film(1), film(2), film(3)]
    );
    assert_eq!(missed(&h), [(Miss::NotHere, vec!["Four".to_string()])]);
    assert_eq!(e.shown("Set").await, ["One"]);
    assert_eq!(ours.shown("Set").await, ["Three", "Two", "One"]);
}

#[tokio::test]
async fn it_works_beside_a_running_server_that_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("media.db");
    let server = Emerald {
        pool: Db::connect(path.to_str().unwrap()).await.unwrap().pool,
    };
    let mut p = plex_in(tmp.path()).await;
    server.movie(Some(1), "M", None, "/media/1.mkv").await;
    p.movie(New {
        guid: "com.plexapp.agents.themoviedb://1?lang=en",
        title: "M",
        ..New::default()
    })
    .await;
    p.seen(1, "com.plexapp.agents.themoviedb://1?lang=en", 1, 0, ago(1))
        .await;
    let plex = read(p).await;
    let library = server.library().await;
    let matcher = Matcher::new(&plex, &library);
    let h = history(&plex, &matcher, 1);

    // The scanner holds the write lock when the import starts.
    let mut scan = server.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("UPDATE movies SET title = 'N'")
        .execute(&mut *scan)
        .await
        .unwrap();
    let mut conn = SqliteConnectOptions::new()
        .filename(&path)
        .busy_timeout(std::time::Duration::from_secs(30))
        .connect()
        .await
        .unwrap();
    let import =
        tokio::spawn(
            async move { apply_watch(&mut conn, "u", &h, &HashMap::new(), &opts()).await },
        );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!import.is_finished());
    scan.commit().await.unwrap();
    assert_eq!(import.await.unwrap().unwrap().watched, 1);
    assert_eq!(server.state("u").await.len(), 1);
}
