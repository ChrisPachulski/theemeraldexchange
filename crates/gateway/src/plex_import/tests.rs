use super::*;
use fixture::{New, PlexDb};

#[path = "../../../media-core/tests/fixtures/plex/fixture.rs"]
mod fixture;

struct House {
    dir: tempfile::TempDir,
    paths: Paths,
    media: sqlx::SqlitePool,
}

const OWNER: &str = "local:01OWNER";
const KIM: &str = "local:01KIM";

/// A claimed server with an owner, two members and three films, running (its
/// pools stay open), beside a Plex where robin and kim have watched some.
async fn house() -> House {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let paths = Paths {
        server_db: data.join("server.db"),
        media_db: data.join("media.db"),
        backups: data.join("backups"),
    };
    let server = auth::db::open(paths.server_db.to_str().unwrap())
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO members (sub, display_name, role, auth_mode, invited_by, joined_at) VALUES \
         ('{OWNER}', 'robin', 'admin', 'local', NULL, '2026-01-01'), \
         ('{KIM}', 'Kimberly', 'user', 'local', '{OWNER}', '2026-01-02'), \
         ('plex:7002', 'sam', 'admin', 'plex', '{OWNER}', '2026-01-03'); \
         INSERT INTO local_accounts VALUES ('{KIM}', 'kim', 'x', 't');"
    )))
    .execute(&server)
    .await
    .unwrap();
    server.close().await;
    let media = media_core::db::Db::connect(paths.media_db.to_str().unwrap())
        .await
        .unwrap()
        .pool;
    for n in 1..=3 {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO media_files VALUES ({n}, '/media/{n}.mkv', 1, 't', NULL, 3600, NULL, \
             NULL, NULL, NULL, '[]', '[]', 't', NULL); \
             INSERT INTO movies (id, tmdb_id, title, added_at, file_id) VALUES ({n}, {n}, 'M', 't', {n});"
        )))
        .execute(&media)
        .await
        .unwrap();
    }

    let config = dir.path().join("Plex Media Server");
    let mut p = PlexDb::create(&config.join("Plug-in Support/Databases"), "/f", "/t").await;
    p.sql("INSERT INTO accounts (id, name) VALUES (7002, 'sam p')")
        .await;
    let mut films = Vec::new();
    for n in 1..=4 {
        let guid = format!("com.plexapp.agents.themoviedb://{n}?lang=en");
        let title = format!("Film {n}");
        films.push((
            p.movie(New {
                guid: &guid,
                title: &title,
                year: Some(2000),
                ..New::default()
            })
            .await,
            n,
        ));
        let at = Some(1_700_000_000 + n);
        p.seen(1, &guid, 1, 0, at).await;
        if n == 2 {
            p.seen(7001, &guid, 1, 0, at).await;
            p.seen(7002, &guid, 1, 0, at).await;
        }
    }
    p.collection(1, "Best", "", &films).await;
    p.close().await;
    House { dir, paths, media }
}

impl House {
    async fn run(&self, opts: Options, answer: bool) -> Result<String, String> {
        self.run_as(&[], opts, answer).await
    }

    async fn run_as(
        &self,
        admin_subs: &[String],
        opts: Options,
        answer: bool,
    ) -> Result<String, String> {
        let mut out = Vec::new();
        let opts = Options {
            path: opts.path.or_else(|| Some(self.dir.path().into())),
            ..opts
        };
        run(&self.paths, admin_subs, &opts, &mut out, &mut || answer).await?;
        Ok(String::from_utf8(out).unwrap())
    }

    async fn rows(&self) -> Vec<(String, i64)> {
        sqlx::query_as("SELECT sub, media_id FROM media_watch_state ORDER BY 1, 2")
            .fetch_all(&self.media)
            .await
            .unwrap()
    }
}

fn users(pairs: &[&str]) -> Options {
    Options {
        users: pairs.iter().map(|s| s.to_string()).collect(),
        yes: true,
        ..Options::default()
    }
}

#[tokio::test]
async fn it_shows_first_and_changes_nothing_until_told_to() {
    let h = house().await;
    let dry = Options {
        dry_run: true,
        yes: true,
        ..Options::default()
    };
    for (opts, answer) in [(dry, true), (Options::default(), false)] {
        let text = h.run(opts, answer).await.unwrap();
        assert!(
            text.contains("4 titles watched or started in Plex, 3 found here"),
            "{text}"
        );
        assert!(text.contains("Nothing was changed"), "{text}");
    }
    assert!(h.rows().await.is_empty());
    assert!(!h.paths.backups.exists());

    // Answering yes does it, after a backup of what was there.
    let text = h.run(Options::default(), true).await.unwrap();
    assert!(
        text.contains("robin: 3 marked watched, 0 to resume"),
        "{text}"
    );
    assert!(
        text.contains("Collections: 1 made, 3 titles added"),
        "{text}"
    );
    let owner = |n| (OWNER.to_string(), n);
    assert_eq!(h.rows().await, [owner(1), owner(2), owner(3)]);
    let backups: Vec<_> = std::fs::read_dir(&h.paths.backups)
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(backups.len(), 1);
    let mut old = SqliteConnectOptions::new()
        .filename(backups[0].path())
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
        .fetch_one(&mut old)
        .await
        .unwrap();
    assert_eq!(n, 0);
    let report =
        std::fs::read_to_string(h.paths.media_db.with_file_name("plex-import-report.txt")).unwrap();
    assert!(report.contains("Film 4 (2000)"), "{report}");

    // Again: nothing to do, and no second backup.
    let text = h.run(users(&[]), true).await.unwrap();
    assert!(text.contains("Nothing to import"), "{text}");
    assert_eq!(std::fs::read_dir(&h.paths.backups).unwrap().count(), 1);
}

#[tokio::test]
async fn nobodys_history_moves_without_being_named() {
    let h = house().await;
    let text = h.run(users(&[]), true).await.unwrap();
    assert!(
        text.contains("robin (Plex account 1, Plex owner): 4 titles -> robin"),
        "{text}"
    );
    assert!(
        text.contains("kim (Plex account 7001): 1 title -> nobody yet"),
        "{text}"
    );
    assert!(text.contains("--plex-user \"kim=MEMBER\""), "{text}");
    // Signed in here with the same Plex account: still only a suggestion.
    assert!(text.contains("--plex-user \"sam p=sam\""), "{text}");
    assert!(
        text.contains("Members here: robin, Kimberly, sam"),
        "{text}"
    );
    assert!(h.rows().await.iter().all(|r| r.0 == OWNER));

    // By sign-in name, by number and sub.
    h.run(users(&["Kim=kim", "7002=plex:7002"]), true)
        .await
        .unwrap();
    let mut rows = h.rows().await;
    rows.retain(|r| r.0 != OWNER);
    assert_eq!(rows, [(KIM.to_string(), 2), ("plex:7002".into(), 2)]);
}

#[tokio::test]
async fn assignments_that_make_no_sense_are_refused_before_anything_is_written() {
    let h = house().await;
    for (pairs, says) in [
        (&["kim"][..], "PLEX NAME=MEMBER"),
        (&["nobody=kim"], "no Plex account is called \"nobody\""),
        (&["kim=stranger"], "nobody here is called \"stranger\""),
        (&["kim=robin"], "two people's histories are not mixed"),
        (&["kim=kim", "7001=sam"], "is named twice"),
    ] {
        let err = h.run(users(pairs), true).await.unwrap_err();
        assert!(err.contains(says), "{pairs:?}: {err}");
    }
    assert!(h.rows().await.is_empty());

    // The owner's history can go elsewhere, or nowhere.
    let text = h
        .run(users(&["robin=none", "kim=robin"]), true)
        .await
        .unwrap();
    assert!(text.contains("left out, as asked"), "{text}");
    assert_eq!(h.rows().await, [(OWNER.to_string(), 2)]);
}

#[tokio::test]
async fn an_owner_that_is_not_clear_is_asked_for() {
    let h = house().await;
    let two = [OWNER.to_string(), "google:1".to_string()];
    let err = h.run_as(&two, users(&[]), true).await.unwrap_err();
    assert!(
        err.contains("no single owner") && err.contains("robin, google:1"),
        "{err}"
    );
    h.run_as(&two, users(&["robin=robin"]), true).await.unwrap();
    assert_eq!(h.rows().await.len(), 3);

    // One owner by ADMIN_SUBS who never signed in is still the owner.
    let h = house().await;
    h.run_as(&["google:1".into()], users(&[]), true)
        .await
        .unwrap();
    assert!(h.rows().await.iter().all(|r| r.0 == "google:1"));
}

#[tokio::test]
async fn it_says_what_is_missing_and_makes_no_database() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths {
        server_db: tmp.path().join("server.db"),
        media_db: tmp.path().join("media.db"),
        backups: tmp.path().join("backups"),
    };
    let go = async |paths: &Paths| {
        run(paths, &[], &users(&[]), &mut Vec::new(), &mut || true)
            .await
            .unwrap_err()
    };
    assert!(go(&paths).await.contains("Start the server once first"));
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);

    let server = auth::db::open(paths.server_db.to_str().unwrap())
        .await
        .unwrap();
    media_core::db::Db::connect(paths.media_db.to_str().unwrap())
        .await
        .unwrap();
    assert!(go(&paths).await.contains("no owner yet"));
    drop(server);

    // A server of another version is not written to.
    let h = house().await;
    sqlx::query("DELETE FROM schema_migrations WHERE version = (SELECT MAX(version) FROM schema_migrations)")
        .execute(&h.media)
        .await
        .unwrap();
    let err = h.run(users(&[]), true).await.unwrap_err();
    assert!(err.contains("different versions"), "{err}");
}

#[test]
fn the_standalone_command_line() {
    let parse = |args: &[&str]| Options::parse(args.iter().map(|s| s.to_string()));
    let o = parse(&[
        "/plex",
        "--plex-user",
        "a=b",
        "--plex-user=c d=e",
        "--dry-run",
    ])
    .unwrap();
    assert_eq!(o.path, Some(PathBuf::from("/plex")));
    assert_eq!(o.users, ["a=b", "c d=e"]);
    assert!(o.dry_run && !o.yes);
    assert!(parse(&["/a", "/b"]).is_err());
    assert!(parse(&["--what"]).unwrap_err().contains("usage"));
    assert!(
        parse(&["--plex-user"])
            .unwrap_err()
            .contains("needs a value")
    );
}
