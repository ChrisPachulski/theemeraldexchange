use std::collections::HashMap;
use std::sync::Arc;

use sqlx::SqlitePool;

use super::lexicon::Kind;
use super::rank::{MemberView, passes};
use super::*;
use crate::db::{EMBED_DIM, serialize_f32};
use index::{CreditRow, Rows, TitleRow};

/// (id, kind, title, year, runtime, votes, rating, lang, cert, genres,
/// keywords, cast, overview)
type Row = (
    i64,
    &'static str,
    &'static str,
    i64,
    i64,
    i64,
    f64,
    &'static str,
    Option<&'static str>,
    &'static [i64],
    &'static [&'static str],
    &'static [&'static str],
    &'static str,
);

#[rustfmt::skip]
const CATALOG: &[Row] = &[
    (1, "movie", "The Matrix", 1999, 136, 25000, 8.2, "en", Some("R"), &[28, 878], &["dystopia", "simulated reality"], &["Keanu Reeves"], "A hacker learns that reality is a simulation run by machines."),
    (2, "movie", "The Matrix Reloaded", 2003, 138, 10000, 7.0, "en", Some("R"), &[28, 878], &["dystopia"], &["Keanu Reeves"], "Neo and the rebels fight the machines again."),
    (3, "movie", "Alien", 1979, 117, 14000, 8.1, "en", Some("R"), &[27, 878], &["spacecraft", "alien", "monster"], &["Sigourney Weaver"], "The crew of a spacecraft is hunted by a deadly creature."),
    (4, "movie", "Galaxy Quest", 1999, 102, 2500, 7.2, "en", Some("PG"), &[35, 878, 12], &["spacecraft", "alien", "parody"], &["Sigourney Weaver", "Tim Allen"], "Washed-up actors from a space show meet real aliens on a spacecraft."),
    (5, "movie", "Big", 1988, 104, 3500, 7.2, "en", Some("PG"), &[35, 14, 10751], &["wish", "toy"], &["Tom Hanks"], "A boy wakes up in the body of a grown man."),
    (6, "movie", "The Money Pit", 1986, 91, 800, 6.3, "en", Some("PG"), &[35], &["house", "renovation"], &["Tom Hanks"], "A couple buys a mansion that falls apart around them."),
    (7, "movie", "Philadelphia", 1993, 125, 4000, 7.7, "en", Some("PG-13"), &[18], &["lawyer", "courtroom"], &["Tom Hanks"], "A lawyer sues the firm that fired him."),
    (8, "movie", "Paddington", 2014, 95, 4000, 7.1, "en", Some("PG"), &[35, 10751, 12], &["bear", "london"], &["Ben Whishaw"], "A polite bear from Peru looks for a home in London."),
    (9, "movie", "Shaun the Sheep Movie", 2015, 85, 1500, 7.0, "en", Some("PG"), &[16, 35, 10751], &["sheep", "farm"], &[], "A flock of sheep heads to the big city to rescue the farmer."),
    (10, "movie", "Airplane!", 1980, 88, 4500, 7.3, "en", Some("PG"), &[35], &["parody", "spoof", "airplane"], &["Leslie Nielsen"], "A former pilot must land a plane after the crew falls ill."),
    (11, "movie", "The Shining", 1980, 144, 16000, 8.2, "en", Some("R"), &[27, 53], &["haunted house", "hotel"], &["Jack Nicholson"], "A writer loses his mind in an isolated hotel."),
    (12, "movie", "Die Hard", 1988, 132, 11000, 7.8, "en", Some("R"), &[28, 53], &["hostage", "heist"], &["Bruce Willis"], "A cop takes on thieves in a tower on Christmas Eve."),
    (13, "movie", "Speed", 1994, 116, 6000, 7.1, "en", Some("R"), &[28, 53, 80], &["bomb", "bus"], &["Keanu Reeves", "Sandra Bullock"], "A bus will explode if it slows down."),
    (14, "movie", "Scream", 1996, 111, 7000, 7.4, "en", Some("R"), &[27, 9648, 80], &["slasher"], &["Neve Campbell"], "A masked killer stalks teenagers."),
    (15, "movie", "Amélie", 2001, 122, 11000, 7.9, "fr", Some("R"), &[35, 10749], &["paris", "whimsical"], &["Audrey Tautou"], "A shy waitress in Paris secretly improves the lives of others."),
    (16, "movie", "Home Movie Nobody Saw", 1994, 80, 2, 3.0, "en", None, &[28], &[], &[], "An action film with almost no votes."),
    (17, "movie", "Unrated Comedy", 1997, 89, 900, 6.5, "en", Some("NR"), &[35], &[], &[], "A funny film that was never certified."),
    (18, "tv", "The Bear", 2022, 30, 2500, 8.3, "en", None, &[18, 35], &["chef", "restaurant", "kitchen"], &["Jeremy Allen White"], "A fine-dining chef runs his family's sandwich shop."),
    (19, "tv", "Chef's Table", 2015, 50, 400, 8.4, "en", None, &[99], &["chef", "cooking", "food"], &[], "Portraits of the world's most renowned chefs."),
    (20, "tv", "Breaking Bad", 2008, 47, 13000, 8.9, "en", None, &[18, 80], &["drug dealer"], &["Bryan Cranston"], "A chemistry teacher turns to making drugs."),
    (21, "movie", "Ratatouille", 2007, 111, 16000, 7.8, "en", Some("G"), &[16, 35, 10751], &["chef", "cooking", "rat", "paris"], &["Patton Oswalt"], "A rat dreams of becoming a chef in a Paris restaurant."),
    (22, "movie", "Spider-Man", 2002, 121, 18000, 7.3, "en", Some("PG-13"), &[28, 878], &["superhero"], &["Tobey Maguire"], "A bitten student becomes a web-slinging hero."),
    (23, "movie", "Spider-Man: No Way Home", 2021, 148, 19000, 8.0, "en", Some("PG-13"), &[28, 878, 12], &["superhero"], &["Tom Holland"], "Peter asks a sorcerer for help and breaks the multiverse."),
    (24, "movie", "Heist", 2001, 109, 600, 6.3, "en", Some("R"), &[80, 53], &["heist"], &["Gene Hackman"], "An aging thief is forced into one last job."),
];

const WATCHED: &[(&str, i64, &str)] = &[
    ("sam", 5, "movie"),
    ("sam", 10, "movie"),
    ("alex", 8, "movie"),
    ("kid", 9, "movie"),
];
const OWNED: &[(i64, &str)] = &[
    (5, "movie"),
    (6, "movie"),
    (1, "movie"),
    (18, "tv"),
    (10, "movie"),
];

/// A deterministic unit vector per title, no model needed: the sum of one
/// pseudo-random direction per genre plus a little per-title noise, so
/// titles sharing genres are neighbours.
fn vector(id: i64, genres: &[i64]) -> Vec<f32> {
    let noise = |seed: i64, scale: f32| -> Vec<f32> {
        let mut s = (seed as u32).wrapping_mul(2_654_435_761).wrapping_add(1);
        (0..EMBED_DIM)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * scale
            })
            .collect()
    };
    let mut v = noise(1_000_000 + id, 0.3);
    for &g in genres {
        v.iter_mut().zip(noise(g, 1.0)).for_each(|(x, y)| *x += y);
    }
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter_mut().for_each(|x| *x /= n);
    v
}

/// A migrated exchange.db holding CATALOG. `dev_tables` adds the stand-in
/// catalog's members / watch_state and fills title_certifications; without
/// them the product shape is exercised (user_feedback, and a certification
/// still only in raw_json).
pub(super) async fn fixture(dev_tables: bool) -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = crate::db::open(&dir.path().join("exchange.db"))
        .await
        .unwrap();
    if dev_tables {
        for ddl in [
            "CREATE TABLE members (member TEXT PRIMARY KEY, rating_cap TEXT)",
            "CREATE TABLE watch_state (member TEXT NOT NULL, tmdb_id INTEGER NOT NULL,
               kind TEXT NOT NULL, watched_at TEXT NOT NULL, PRIMARY KEY (member, tmdb_id, kind))",
            "INSERT INTO members VALUES ('alex', NULL), ('sam', 'R'), ('kid', 'PG')",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
    }
    let mut person_ids: HashMap<&str, i64> = HashMap::new();
    for &(
        id,
        kind,
        title,
        year,
        runtime,
        votes,
        rating,
        lang,
        cert,
        genres,
        keywords,
        cast,
        overview,
    ) in CATALOG
    {
        let raw = match (dev_tables, cert) {
            (false, Some(c)) => Some(format!("{{\"certification\":\"{c}\"}}")),
            _ => None,
        };
        sqlx::query(
            "INSERT INTO titles (tmdb_id, kind, title, year, runtime, vote_count, vote_average,
                                 original_language, overview, fetched_at, raw_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, '2026-01-01T00:00:00+00:00', ?)",
        )
        .bind(id)
        .bind(kind)
        .bind(title)
        .bind(year)
        .bind(runtime)
        .bind(votes)
        .bind(rating)
        .bind(lang)
        .bind(overview)
        .bind(raw)
        .execute(&pool)
        .await
        .unwrap();
        if let (true, Some(c)) = (dev_tables, cert) {
            sqlx::query("INSERT INTO title_certifications VALUES (?, ?, ?)")
                .bind(id)
                .bind(kind)
                .bind(c)
                .execute(&pool)
                .await
                .unwrap();
        }
        for g in genres {
            sqlx::query("INSERT INTO title_genres VALUES (?, ?, ?)")
                .bind(id)
                .bind(kind)
                .bind(g)
                .execute(&pool)
                .await
                .unwrap();
        }
        for k in keywords {
            sqlx::query("INSERT INTO title_keywords VALUES (?, ?, ?, ?)")
                .bind(id)
                .bind(kind)
                .bind((text::hash(k) >> 24) as i64)
                .bind(k)
                .execute(&pool)
                .await
                .unwrap();
        }
        for (i, name) in cast.iter().enumerate() {
            let next = person_ids.len() as i64 + 1;
            let pid = *person_ids.entry(name).or_insert(next);
            sqlx::query("INSERT INTO title_cast VALUES (?, ?, ?, ?, ?)")
                .bind(id)
                .bind(kind)
                .bind(pid)
                .bind(name)
                .bind(i as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO title_features (tmdb_id, kind, feature_json, embedding, dim, computed_at)
             VALUES (?, ?, '{}', ?, ?, '2026-01-01T00:00:00+00:00')",
        )
        .bind(id)
        .bind(kind)
        .bind(serialize_f32(&vector(id, genres)))
        .bind(EMBED_DIM as i64)
        .execute(&pool)
        .await
        .unwrap();
    }
    for &(id, kind) in OWNED {
        sqlx::query("INSERT INTO library_items VALUES (?, ?, 'radarr', '2026-01-01')")
            .bind(kind)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    for &(member, id, kind) in WATCHED {
        if dev_tables {
            sqlx::query("INSERT INTO watch_state VALUES (?, ?, ?, '2026-01-01')")
                .bind(member)
                .bind(id)
                .bind(kind)
                .execute(&pool)
                .await
                .unwrap();
        } else {
            sqlx::query("INSERT INTO user_feedback VALUES (?, ?, ?, 'watched', '2026-01-01')")
                .bind(member)
                .bind(kind)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
    }
    (dir, pool)
}

async fn service(dev_tables: bool) -> (tempfile::TempDir, Arc<Service>) {
    let (dir, pool) = fixture(dev_tables).await;
    // No model directory: ranking runs on words, tone, anchors and quality.
    let svc = Arc::new(Service::new(pool, dir.path().join("no-model")));
    (dir, svc)
}

async fn ask(svc: &Arc<Service>, query: &str, members: &[&str]) -> Response {
    svc.search(Request {
        query: query.into(),
        members: members.iter().map(|m| m.to_string()).collect(),
        k: 10,
        caps: None,
    })
    .await
    .unwrap()
}

fn titles(r: &Response) -> Vec<&str> {
    r.results.iter().map(|h| h.title.as_str()).collect()
}

#[tokio::test]
async fn known_titles_lead() {
    let (_dir, svc) = service(true).await;
    for (q, want) in [
        ("the matrix", "The Matrix"),
        ("matrix", "The Matrix"),
        ("spiderman", "Spider-Man"),
        ("spider-man", "Spider-Man"),
        ("the matrx", "The Matrix"),
        ("amelie", "Amélie"),
        ("alien", "Alien"),
        ("big", "Big"),
        ("die hard", "Die Hard"),
        ("padington", "Paddington"),
    ] {
        let r = ask(&svc, q, &[]).await;
        assert_eq!(titles(&r).first(), Some(&want), "{q}: {:?}", titles(&r));
    }
    // The sequel follows its namesake.
    let r = ask(&svc, "the matrix", &[]).await;
    assert_eq!(titles(&r)[1], "The Matrix Reloaded");
}

#[tokio::test]
async fn hard_filters_hold_for_every_result() {
    let (_dir, svc) = service(true).await;
    let ix = svc.index().await.unwrap();
    let household = household::Household::detect(svc.pool.clone())
        .await
        .unwrap();
    let queries = [
        "something funny under 90 minutes we haven't seen",
        "90s action no horror",
        "short animated movie for the kids",
        "like Alien but less scary",
        "tom hanks comedy from the 80s we own",
        "tv show about chefs",
        "comedy we own",
        "movies to add",
        "something we haven't seen",
        "PG or under",
        "not too long, no horror, no action",
        "french film",
        "nothing in english",
        "sci-fi before 2000",
        "keanu reeves action over 2 hours",
        "a 90 minute comedy",
        "anything",
        "family friendly comedy from 2010 or later",
        "R-rated thriller",
        "something scary",
        "like the matrix",
        "old movies under 2 hours we own that we haven't seen",
    ];
    for q in queries {
        for members in [
            vec![],
            vec!["sam"],
            vec!["kid"],
            vec!["alex", "kid"],
            vec!["alex"],
        ] {
            let members: Vec<String> = members.iter().map(|m| m.to_string()).collect();
            let res = svc
                .search(Request {
                    query: q.into(),
                    members: members.clone(),
                    k: 50,
                    caps: None,
                })
                .await
                .unwrap();
            // Rebuild the filter view independently and re-check each hit.
            let names = household.member_names().await.unwrap();
            let ctx = parse::Context {
                now_year: ix.now_year,
                members: &names,
            };
            let mut parsed = parse::parse(q, &ix.index, &ctx);
            if members.is_empty() {
                parsed.watched = None;
            }
            let flags = |rows: Vec<(String, i64)>| {
                let mut v = vec![false; ix.len()];
                for (kind, id) in rows {
                    v[ix.doc_of(&kind, id).unwrap() as usize] = true;
                }
                v
            };
            let mut view = MemberView {
                cap: household.cap(&members, None).await.unwrap(),
                owned: Some(flags(household.owned().await.unwrap())),
                ..MemberView::default()
            };
            for m in &members {
                view.watched
                    .push((m.clone(), flags(household.watched(m).await.unwrap())));
            }
            for h in &res.results {
                assert!(
                    passes(&ix, &parsed, &view, h.doc),
                    "{q} / {members:?}: {}",
                    h.title
                );
            }
            let allowed = (0..ix.len() as u32)
                .filter(|&d| passes(&ix, &parsed, &view, d))
                .count();
            assert_eq!(res.results.len(), allowed.min(50), "{q} / {members:?}");
        }
    }
}

#[tokio::test]
async fn the_brief_examples_on_the_fixture() {
    let (_dir, svc) = service(true).await;
    // Alex (no cap) has not seen Airplane!, Sam has: asking together drops it.
    let r = ask(
        &svc,
        "something funny under 90 minutes we haven't seen",
        &["alex", "sam"],
    )
    .await;
    assert!(!titles(&r).contains(&"Airplane!"));
    assert!(r.results.iter().all(|h| h.runtime.is_some_and(|m| m < 90)));
    // Sam's R cap also drops everything uncertified, leaving one comedy.
    assert_eq!(titles(&r), ["Shaun the Sheep Movie"]);
    let why = &r.results[0].why;
    assert!(why.iter().any(|w| w == "comedy"), "{why:?}");
    assert!(why.iter().any(|w| w == "not watched by sam"), "{why:?}");
    assert!(why.iter().any(|w| w == "85 min"), "{why:?}");

    let r = ask(&svc, "90s action no horror", &[]).await;
    assert_eq!(titles(&r)[0], "The Matrix");
    assert!(titles(&r).contains(&"Speed"));
    // The two-vote title is allowed but never leads.
    assert_eq!(titles(&r).last(), Some(&"Home Movie Nobody Saw"));

    let r = ask(&svc, "short animated movie for the kids", &[]).await;
    assert_eq!(titles(&r), ["Shaun the Sheep Movie"]);

    let r = ask(&svc, "like Alien but less scary", &[]).await;
    assert_eq!(titles(&r)[0], "Galaxy Quest", "{:?}", titles(&r));
    assert!(!titles(&r).contains(&"Alien"));
    assert!(r.results[0].why.iter().any(|w| w == "like Alien"));

    let r = ask(&svc, "tom hanks comedy from the 80s we own", &[]).await;
    assert_eq!(titles(&r), ["Big", "The Money Pit"]);
    assert!(r.results[0].why.iter().any(|w| w == "with Tom Hanks"));
    assert!(r.results[0].why.iter().any(|w| w == "in library"));

    let r = ask(&svc, "tv show about chefs", &[]).await;
    let mut top = titles(&r)[..2].to_vec();
    top.sort_unstable();
    assert_eq!(top, ["Chef's Table", "The Bear"]);
    assert!(r.results.iter().all(|h| h.kind == Kind::Tv));
}

#[tokio::test]
async fn only_limits_rank_by_quality() {
    let (_dir, svc) = service(true).await;
    let r = ask(&svc, "something under 90 minutes", &[]).await;
    assert_eq!(titles(&r)[0], "Breaking Bad");
    assert_eq!(titles(&r).last(), Some(&"Home Movie Nobody Saw"));
    let r = ask(&svc, "a movie under 90 minutes", &[]).await;
    assert_eq!(titles(&r)[0], "Airplane!");
}

#[tokio::test]
async fn rating_caps_fail_closed() {
    let (_dir, svc) = service(true).await;
    let ix = svc.index().await.unwrap();
    let cert = |h: &rank::Hit| ix.docs[h.doc as usize].cert;
    // The kid is capped at PG: nothing above, nothing uncertified (which is
    // every show here, and the NR comedy).
    let r = ask(&svc, "comedy", &["kid"]).await;
    assert!(!r.results.is_empty());
    assert!(r.results.iter().all(|h| cert(h) <= 1), "{:?}", titles(&r));
    assert!(!titles(&r).contains(&"Unrated Comedy"));
    assert_eq!(r.parsed["rating_cap"], "PG");
    assert!(
        ask(&svc, "tv show about chefs", &["kid"])
            .await
            .results
            .is_empty()
    );
    // Asking by name does not get around the cap.
    assert!(!titles(&ask(&svc, "the matrix", &["kid"]).await).contains(&"The Matrix"));
    // The strictest cap of a group binds.
    let r = ask(&svc, "action", &["alex", "kid"]).await;
    assert!(r.results.iter().all(|h| cert(h) <= 1));
    // R allows R but still not the uncertified.
    let r = ask(&svc, "comedy", &["sam"]).await;
    assert!(!titles(&r).contains(&"Unrated Comedy"));
    assert!(titles(&ask(&svc, "the matrix", &["sam"]).await).contains(&"The Matrix"));
    // "Looked up, TMDB has none" is stored as an empty certificate: still
    // not shown under a cap.
    sqlx::query("INSERT INTO title_certifications VALUES (18, 'tv', '')")
        .execute(&svc.pool)
        .await
        .unwrap();
    assert!(svc.refresh().await.unwrap());
    assert!(
        ask(&svc, "tv show about chefs", &["sam"])
            .await
            .results
            .iter()
            .all(|h| h.title != "The Bear")
    );
    // No cap: everything.
    assert!(titles(&ask(&svc, "comedy", &["alex"]).await).contains(&"Unrated Comedy"));
}

#[tokio::test]
async fn watched_and_owned_use_the_household() {
    let (_dir, svc) = service(true).await;
    let r = ask(&svc, "comedy we haven't seen", &["sam", "alex"]).await;
    for seen in ["Big", "Airplane!", "Paddington"] {
        assert!(!titles(&r).contains(&seen), "{seen}");
    }
    let r = ask(&svc, "something to rewatch", &["sam"]).await;
    assert_eq!(titles(&r).len(), 2);
    let r = ask(&svc, "comedy to add", &[]).await;
    assert!(!titles(&r).contains(&"Big"));
    assert!(titles(&r).contains(&"Paddington"));
    // No member: the watched filter cannot apply, and the answer says so.
    let r = ask(&svc, "comedy we haven't seen", &[]).await;
    assert!(titles(&r).contains(&"Big"));
    assert_eq!(
        r.parsed["notes"][0],
        "watched filter ignored: no member given"
    );
}

/// A live server knows old plays and the library from the tables the gateway
/// fills (migrations 0011 and 0012), not from user_feedback and library_items.
#[tokio::test]
async fn old_plays_and_the_sent_library_count_on_a_live_server() {
    let (_dir, pool) = fixture(false).await;
    sqlx::raw_sql(
        "DELETE FROM user_feedback; DELETE FROM library_items;
         CREATE TABLE IF NOT EXISTS watch_history (
           sub TEXT NOT NULL, kind TEXT NOT NULL, tmdb_id INTEGER NOT NULL, ts TEXT NOT NULL,
           PRIMARY KEY (sub, kind, tmdb_id));
         CREATE TABLE IF NOT EXISTS household_lists (
           sub TEXT NOT NULL, kind TEXT NOT NULL, list TEXT NOT NULL, json TEXT NOT NULL,
           digest TEXT NOT NULL, ts TEXT NOT NULL, PRIMARY KEY (sub, kind, list));
         INSERT INTO watch_history VALUES ('sam', 'movie', 7, '2024-01-01');
         INSERT INTO household_lists VALUES
           ('', 'movie', 'library', '[{\"tmdbId\":7},{\"tmdbId\":9}]', 'd', '2026-01-01'),
           ('sam', 'movie', 'feedback', '{\"liked\":[{\"id\":3}]}', 'd', '2026-01-01');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let h = household::Household::detect(pool).await.unwrap();
    assert_eq!(h.watched("sam").await.unwrap(), [("movie".to_string(), 7)]);
    assert!(h.watched("alex").await.unwrap().is_empty());
    let owned = h.owned().await.unwrap();
    assert_eq!(owned, [("movie".to_string(), 7), ("movie".to_string(), 9)]);
}

#[tokio::test]
async fn the_product_shape_uses_feedback_rows_and_sent_caps() {
    let (_dir, svc) = service(false).await;
    let req = |query: &str, caps: Option<&[(&str, Option<&str>)]>| Request {
        query: query.into(),
        members: vec!["sam".into()],
        k: 10,
        caps: caps.map(|c| {
            c.iter()
                .map(|(m, cap)| (m.to_string(), cap.map(str::to_string)))
                .collect()
        }),
    };
    // No cap vouched for the member: refused, not guessed.
    assert!(svc.search(req("comedy", None)).await.is_err());
    // Certification comes from raw_json; watched from user_feedback.
    let r = svc
        .search(req("comedy we haven't seen", Some(&[("sam", Some("PG"))])))
        .await
        .unwrap();
    assert!(titles(&r).contains(&"Paddington"));
    assert!(!titles(&r).contains(&"Big"), "sam watched Big");
    assert!(!titles(&r).contains(&"Amélie"), "R is above PG");
    let r = svc
        .search(req("comedy", Some(&[("sam", None)])))
        .await
        .unwrap();
    assert!(titles(&r).contains(&"Unrated Comedy"));
}

#[tokio::test]
async fn refresh_follows_the_catalog() {
    let (_dir, svc) = service(true).await;
    assert_eq!(svc.index().await.unwrap().len(), CATALOG.len());
    assert!(!svc.refresh().await.unwrap(), "nothing changed");
    sqlx::query(
        "INSERT INTO titles (tmdb_id, kind, title, year, runtime, vote_count, vote_average,
                             fetched_at) VALUES (99, 'movie', 'Zanzibar Nights', 2020, 100, 500,
                             7.0, '2026-06-01T00:00:00+00:00')",
    )
    .execute(&svc.pool)
    .await
    .unwrap();
    assert!(svc.refresh().await.unwrap());
    let r = ask(&svc, "zanzibar nights", &[]).await;
    assert_eq!(titles(&r)[0], "Zanzibar Nights");
    assert_eq!(r.results[0].kind, Kind::Movie);
}

#[tokio::test]
async fn response_json_has_the_contract_fields() {
    let (_dir, svc) = service(true).await;
    let v = ask(&svc, "tom hanks comedy under 2 hours", &["alex"])
        .await
        .to_json();
    let first = &v["results"][0];
    for field in [
        "tmdb_id", "kind", "title", "year", "runtime", "score", "why",
    ] {
        assert!(!first[field].is_null(), "{field}");
    }
    assert_eq!(v["parsed"]["people"][0], "Tom Hanks");
    assert_eq!(v["parsed"]["runtime"]["max"], 119);
    assert_eq!(v["parsed"]["genres"][0]["name"], "comedy");
}

/// CATALOG as plain rows: what a build without SQLite starts from.
fn rows() -> Rows {
    let mut out = Rows::default();
    for &(id, kind, title, year, runtime, votes, rating, lang, cert, genres, kws, cast, plot) in
        CATALOG
    {
        let k = Kind::from_name(kind).unwrap();
        out.titles.push(TitleRow {
            tmdb_id: id as u32,
            kind: k,
            title: title.into(),
            overview: Some(plot.into()),
            year: Some(year as i32),
            runtime: Some(runtime as u32),
            votes: votes as u32,
            rating: rating as f32,
            lang: Some(lang.into()),
            certification: cert.map(Into::into),
            vector: Some(index::quantize(&vector(id, genres))),
            ..TitleRow::default()
        });
        out.genres.extend(genres.iter().map(|&g| (id, k, g)));
        out.keywords
            .extend(kws.iter().map(|&w| (id, k, w.to_string())));
        out.credits
            .extend(cast.iter().enumerate().map(|(i, name)| CreditRow {
                tmdb_id: id,
                kind: k,
                person_id: (text::hash(name) >> 1) as i64,
                name: name.to_string(),
                order: Some(i as i64),
                job: None,
            }));
    }
    out
}

fn parsed_on(ix: &Index, query: &str) -> parse::Parsed {
    let ctx = parse::Context {
        now_year: ix.now_year,
        members: &[],
    };
    parse::parse(query, ix, &ctx)
}

#[tokio::test]
async fn plain_rows_and_sqlite_build_the_same_index() {
    let plain = Index::from_rows(rows(), 2026);
    let (_dir, svc) = service(true).await;
    let loaded = svc.index().await.unwrap();
    assert_eq!(plain.now_year, loaded.now_year);
    for query in [
        "tom hanks comedy under 2 hours",
        "something like the matrix",
        "chef show",
        "a machine simulation",
    ] {
        let ask = |ix: &Index| -> Vec<String> {
            let p = parsed_on(ix, query);
            rank::rank(ix, &p, &MemberView::default(), &Evidence::default(), 5)
                .into_iter()
                .map(|h| h.title)
                .collect()
        };
        assert_eq!(ask(&plain), ask(&loaded), "{query}");
        assert!(!ask(&plain).is_empty());
    }
}

#[test]
fn a_description_is_scored_by_meaning_words_and_era() {
    let ix = Index::from_rows(rows(), 2026);
    let query = "I saw this on tv as a kid in the early 90s and forgot the name. A cop is stuck \
                 in a tower with some thieves on christmas eve. He crawls through the vents and \
                 there was a limousine driver waiting downstairs the whole time.";
    let p = parsed_on(&ix, query);
    assert!(p.descriptive);
    let hints = hints::read(query, ix.now_year);
    assert!(hints.remembered);
    let q = vector(12, &[28, 53]);
    let evidence = Evidence {
        query_vec: Some(&q),
        own_vectors: true,
        hints: Some(hints),
        ..Evidence::default()
    };
    let hits = rank::rank(&ix, &p, &MemberView::default(), &evidence, 5);
    assert_eq!(hits[0].title, "Die Hard");
    // A cap still binds: the filters come before any score.
    let view = MemberView {
        cap: Some(1),
        ..MemberView::default()
    };
    let hits = rank::rank(&ix, &p, &view, &evidence, 5);
    assert!(hits.iter().all(|h| rank::passes(&ix, &p, &view, h.doc)));
    assert!(!hits.iter().any(|h| h.title == "Die Hard"));
}

#[tokio::test]
async fn search_stays_on_the_recommender_vectors_without_its_own_model() {
    let (dir, pool) = fixture(true).await;
    let svc = Arc::new(
        Service::new(pool, dir.path().join("no-model"))
            .with_search_model(dir.path().join("no-search-model")),
    );
    assert_eq!(svc.keep_up_vectors().await.unwrap(), 0);
    assert_eq!(svc.index().await.unwrap().source.space, Space::Features);
    assert_eq!(titles(&ask(&svc, "the matrix", &[]).await)[0], "The Matrix");
}

/// The whole path with the real model: made in the background, picked up by a
/// refresh, kept up when a title changes. Skips without EEX_GTE_DIR.
#[tokio::test]
async fn own_vectors_are_made_then_searched_then_kept_up() {
    let Some(gte) = std::env::var_os("EEX_GTE_DIR") else {
        return;
    };
    let (dir, pool) = fixture(true).await;
    let svc = Arc::new(
        Service::new(pool, dir.path().join("no-model")).with_search_model(PathBuf::from(gte)),
    );
    assert_eq!(svc.index().await.unwrap().source.space, Space::Features);
    assert_eq!(svc.keep_up_vectors().await.unwrap(), CATALOG.len());
    assert!(svc.refresh().await.unwrap());
    assert_ne!(svc.index().await.unwrap().source.space, Space::Features);
    let query = "Trying to remember a movie I saw years ago. An uptight waitress in France keeps \
                 doing small kind things for strangers without telling them, and slowly falls in \
                 love. The colours were very green and red and the music had an accordion.";
    assert_eq!(titles(&ask(&svc, query, &[]).await)[0], "Amélie");

    assert_eq!(svc.keep_up_vectors().await.unwrap(), 0, "nothing moved");
    sqlx::query(
        "UPDATE titles SET overview = 'Two brothers race pigeons.', fetched_at = '2026-06-02'
         WHERE tmdb_id = 24",
    )
    .execute(&svc.pool)
    .await
    .unwrap();
    assert_eq!(svc.keep_up_vectors().await.unwrap(), 1);
    assert!(svc.refresh().await.unwrap());
}
