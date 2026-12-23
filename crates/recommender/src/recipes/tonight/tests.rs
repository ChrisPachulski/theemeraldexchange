//! The Tonight ranking over a synthetic catalog (no household data exists in
//! the repository): the watch-state tiers, the veto floor, resume, cold
//! start, runtime fit, diversity, determinism, the taste cache, and a timed
//! run of 1,000 candidates.

use std::time::Instant;

use super::*;

pub(crate) const ALEX: &str = "plex:1001";
pub(crate) const SAM: &str = "plex:1002";
/// 2026-12-22T20:00:00Z, a Tuesday.
pub(crate) const NOW: i64 = 1_798_056_000;
const DAY: i64 = 86_400;

const GENRES: [i64; 8] = [28, 35, 18, 27, 878, 10749, 99, 16];

/// A deterministic unit-ish vector near its cluster's axis.
fn embedding(seed: u64, cluster: usize) -> Vec<f32> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut v: Vec<f32> = (0..crate::db::EMBED_DIM)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ((x % 2001) as f32 / 1000.0 - 1.0) * 0.05
        })
        .collect();
    for d in 0..8 {
        v[cluster * 8 + d] += 1.0;
    }
    v
}

pub(crate) struct Db {
    _dir: tempfile::TempDir,
    pub pool: SqlitePool,
    pub caches: Arc<Caches>,
}

/// `movies` + `shows` titles; title i sits in cluster i % 8 (one genre each).
pub(crate) async fn db(movies: i64, shows: i64) -> Db {
    let dir = tempfile::tempdir().unwrap();
    let pool = crate::db::open(&dir.path().join("exchange.db"))
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    for (kind, n) in [("movie", movies), ("tv", shows)] {
        for id in 1..=n {
            let cluster = (id % 8) as usize;
            sqlx::query(
                "INSERT INTO titles(tmdb_id, kind, title, year, vote_average, vote_count,
                                    popularity, status, adult, fetched_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, 'Released', 0, '2026-01-01')",
            )
            .bind(id)
            .bind(kind)
            .bind(format!("{kind} {id}"))
            .bind(1990 + id % 35)
            .bind(5.0 + (id % 40) as f64 / 10.0)
            .bind(100 + (id * 37) % 5000)
            .bind(1.0 + (id % 50) as f64)
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query("INSERT INTO title_genres VALUES (?, ?, ?)")
                .bind(id)
                .bind(kind)
                .bind(GENRES[cluster])
                .execute(&mut *tx)
                .await
                .unwrap();
            let seed = id as u64 * 2 + u64::from(kind == "tv");
            sqlx::query("INSERT INTO title_features VALUES (?, ?, '{}', ?, 384, '2026-01-01')")
                .bind(id)
                .bind(kind)
                .bind(crate::db::serialize_f32(&embedding(seed, cluster)))
                .execute(&mut *tx)
                .await
                .unwrap();
        }
    }
    tx.commit().await.unwrap();
    Db {
        _dir: dir,
        pool,
        caches: Arc::new(Caches::with_year(2026)),
    }
}

pub(crate) async fn feedback(pool: &SqlitePool, sub: &str, kind: &str, id: i64, signal: &str) {
    sqlx::query(
        "INSERT OR REPLACE INTO user_feedback VALUES (?, ?, ?, ?, '2026-06-01T00:00:00.000000+00:00')",
    )
    .bind(sub)
    .bind(kind)
    .bind(id)
    .bind(signal)
    .execute(pool)
    .await
    .unwrap();
}

fn cand(kind: Kind, id: i64) -> Candidate {
    Candidate {
        tmdb_id: id,
        kind,
        added_at: Some(NOW - 400 * DAY),
        runtime_min: Some(100.0),
        members: HashMap::new(),
    }
}

fn movie(id: i64) -> Candidate {
    cand(Kind::Movie, id)
}

fn state(c: &mut Candidate, sub: &str, s: MemberState) {
    c.members.insert(sub.into(), s);
}

/// 20:00 on a Tuesday: 3 h 15 min of evening left.
fn request(members: &[&str], candidates: Vec<Candidate>, n: usize) -> Request {
    Request {
        members: members.iter().map(|m| m.to_string()).collect(),
        candidates,
        local_hour: 20,
        local_minute: 0,
        weekday: 1,
        now: Some(NOW),
        n,
    }
}

async fn run(d: &Db, req: Request) -> Ranked {
    rank(&d.pool, &d.caches, req).await.unwrap()
}

fn ids(r: &Ranked) -> Vec<i64> {
    r.items.iter().map(|i| i.tmdb_id).collect()
}

#[tokio::test]
async fn finished_titles_leave_and_partly_watched_ones_only_fill() {
    let d = db(40, 0).await;
    let mut c: Vec<Candidate> = (1..=6).map(movie).collect();
    let watched = || MemberState {
        watched: true,
        ..Default::default()
    };
    // 1: both finished. 2: only Alex finished. 3: Sam is past the credits.
    state(&mut c[0], ALEX, watched());
    state(&mut c[0], SAM, watched());
    state(&mut c[1], ALEX, watched());
    state(
        &mut c[2],
        SAM,
        MemberState {
            progress: Some(0.97),
            ..Default::default()
        },
    );
    let r = run(&d, request(&[ALEX, SAM], c.clone(), 10)).await;
    let got = ids(&r);
    assert!(!got.contains(&1), "finished by everyone: {got:?}");
    // The two titles someone finished come after everything nobody has seen.
    assert_eq!(got.len(), 5);
    let tail: HashSet<i64> = got[3..].iter().copied().collect();
    assert_eq!(tail, HashSet::from([2, 3]));
    assert!(r.items[..3].iter().all(|i| i.tier == "unwatched"));
    assert!(r.items[3..].iter().all(|i| i.tier == "partly_watched"));
    assert_eq!(r.items[3].reason, "not everyone here has seen it");
    assert_eq!(r.diag["excluded_finished"], 1);

    // Alone, Alex never sees what Alex finished.
    let r = run(&d, request(&[ALEX], c, 10)).await;
    assert!(!ids(&r).contains(&1) && !ids(&r).contains(&2));
}

#[tokio::test]
async fn a_veto_beats_another_members_like() {
    let d = db(160, 0).await;
    // Alex loves cluster 0 (ids divisible by 8); Sam vetoed one of them and
    // dislikes a handful more.
    for id in (8..=80).step_by(8) {
        feedback(&d.pool, ALEX, "movie", id, "like").await;
    }
    feedback(&d.pool, SAM, "movie", 96, "dislike").await;
    for id in [8, 16, 24, 32, 40] {
        feedback(&d.pool, SAM, "movie", id, "dislike").await;
    }
    for id in (9..=49).step_by(8) {
        feedback(&d.pool, SAM, "movie", id, "watched").await;
    }
    let cands: Vec<Candidate> = (88..=160).map(movie).collect();

    let alone = run(&d, request(&[ALEX], cands.clone(), 10)).await;
    assert_eq!(alone.diag["path"], "taste");
    assert!(ids(&alone).contains(&96), "Alex alone: {:?}", ids(&alone));
    let alex_top = alone.items[0].tmdb_id;
    assert_eq!(alex_top % 8, 0, "Alex's top pick is from the liked cluster");
    assert!(alone.items[0].reason.starts_with("matches movie "));

    let room = run(&d, request(&[ALEX, SAM], cands.clone(), 73)).await;
    assert!(!ids(&room).contains(&96), "the vetoed title is out");
    assert_eq!(room.diag["excluded_vetoed"], 1);
    // Least misery: what Alex loves and Sam dislikes does not lead the room.
    let taste = |r: &Ranked, id: i64| {
        r.items
            .iter()
            .find(|i| i.tmdb_id == id)
            .unwrap()
            .parts
            .taste
    };
    let alone_all = run(&d, request(&[ALEX], cands, 73)).await;
    for id in [104, 112, 120] {
        assert!(taste(&alone_all, id) > 0.0);
        assert!(
            taste(&room, id) < 0.0,
            "cluster-0 title {id} must be dragged below neutral by Sam: {}",
            taste(&room, id)
        );
    }
    assert_ne!(room.items[0].tmdb_id % 8, 0);
}

#[tokio::test]
async fn resume_candidates_and_next_episodes_lead() {
    let d = db(40, 40).await;
    let mut c: Vec<Candidate> = (1..=12).map(movie).collect();
    c.extend((1..=12).map(|i| cand(Kind::Tv, i)));
    // Movie 5: 40% in, played yesterday. Show 3: on S2 E4 since last week.
    state(
        &mut c[4],
        ALEX,
        MemberState {
            progress: Some(0.4),
            last_played: Some(NOW - DAY),
            ..Default::default()
        },
    );
    state(
        &mut c[14],
        ALEX,
        MemberState {
            started: true,
            season: Some(2),
            episode: Some(4),
            last_played: Some(NOW - 6 * DAY),
            ..Default::default()
        },
    );
    // Movie 6: abandoned two years ago; no lift left.
    state(
        &mut c[5],
        ALEX,
        MemberState {
            progress: Some(0.3),
            last_played: Some(NOW - 730 * DAY),
            ..Default::default()
        },
    );
    let r = run(&d, request(&[ALEX], c, 8)).await;
    assert_eq!((r.items[0].kind, r.items[0].tmdb_id), (Kind::Movie, 5));
    assert_eq!(r.items[0].reason, "resume · 60 min left");
    assert!(r.items[0].resume);
    let show = r
        .items
        .iter()
        .find(|i| i.kind == Kind::Tv && i.tmdb_id == 3)
        .expect("the started show is in the row");
    assert_eq!(show.reason, "next up · S2 E4");
    assert_eq!((show.season, show.episode), (Some(2), Some(4)));
    assert!(
        r.items
            .iter()
            .position(|i| i.kind == Kind::Tv && i.tmdb_id == 3)
            < Some(3)
    );
    let stale = r
        .items
        .iter()
        .find(|i| i.kind == Kind::Movie && i.tmdb_id == 6);
    assert!(stale.is_none_or(|i| i.parts.resume < 1e-6));
}

#[tokio::test]
async fn a_room_takes_the_furthest_behind_members_episode() {
    let d = db(0, 8).await;
    let mut c = vec![cand(Kind::Tv, 1)];
    let at = |season, episode| MemberState {
        started: true,
        season: Some(season),
        episode: Some(episode),
        last_played: Some(NOW - DAY),
        ..Default::default()
    };
    state(&mut c[0], ALEX, at(2, 4));
    state(&mut c[0], SAM, at(1, 9));
    let r = run(&d, request(&[ALEX, SAM], c, 5)).await;
    assert_eq!((r.items[0].season, r.items[0].episode), (Some(1), Some(9)));
}

#[tokio::test]
async fn a_new_household_falls_back_to_quality_and_recency() {
    let d = db(80, 0).await;
    let mut c: Vec<Candidate> = (1..=40).map(movie).collect();
    // Ratings climb with id % 40; 37 is among the best and was added today.
    c[36].added_at = Some(NOW - 3600);
    let r = run(&d, request(&[ALEX], c, 5)).await;
    assert_eq!(r.diag["path"], "cold_start");
    assert!(r.items.iter().all(|i| i.parts.taste == 0.0));
    assert_eq!(r.items[0].tmdb_id, 37);
    assert_eq!(r.items[0].reason, "new in the library");
    // The rest of the row is well-rated titles, not arbitrary ones.
    assert!(
        r.items.iter().all(|i| i.parts.quality > 0.0),
        "{:?}",
        r.items
    );

    // A title the recommender has never heard of still ranks.
    let unknown = vec![movie(9_000_001), movie(9_000_002)];
    let r = run(&d, request(&[ALEX], unknown, 5)).await;
    assert_eq!(ids(&r), vec![9_000_001, 9_000_002]);
    assert_eq!(r.diag["not_in_catalog"], 2);
    assert_eq!(r.items[0].reason, "unwatched in your library");
}

#[test]
fn the_evening_runs_out() {
    // Tuesday 20:00 -> 23:15; Friday runs to 00:30; daytime is unconstrained.
    assert_eq!(minutes_left(20, 0, 1), Some(195.0));
    assert_eq!(minutes_left(20, 0, 4), Some(270.0));
    assert_eq!(minutes_left(14, 0, 1), None);
    // 00:10 on Saturday morning is still Friday night.
    assert_eq!(minutes_left(0, 10, 5), Some(20.0f64.max(30.0)));
    // Past wind-down there is always room for something short.
    assert_eq!(minutes_left(23, 50, 1), Some(30.0));
    assert_eq!(runtime_fit(Some(90.0), Some(195.0)), 1.0);
    assert_eq!(runtime_fit(Some(225.0), Some(195.0)), 0.5);
    assert_eq!(runtime_fit(Some(400.0), Some(195.0)), 0.0);
    assert_eq!(runtime_fit(Some(400.0), None), 1.0);
}

#[tokio::test]
async fn a_long_film_loses_late_on_a_weeknight() {
    let d = db(80, 0).await;
    // 17 and 57 share a cluster and a rating (id % 40); only runtime differs.
    let mut long = movie(17);
    long.runtime_min = Some(190.0);
    let mut short = movie(57);
    short.runtime_min = Some(88.0);
    let mut late = request(&[ALEX], vec![long.clone(), short.clone()], 2);
    late.local_hour = 21;
    let r = run(&d, late).await;
    assert_eq!(ids(&r), vec![57, 17]);
    assert_eq!(r.items[0].reason, "fits tonight · 88 min");
    // On a Saturday afternoon runtime says nothing.
    let mut day = request(&[ALEX], vec![long, short], 2);
    (day.local_hour, day.weekday) = (14, 5);
    let r = run(&d, day).await;
    assert_eq!(r.items[0].parts.runtime, r.items[1].parts.runtime);
}

#[tokio::test]
async fn the_row_is_not_one_cluster() {
    let d = db(400, 0).await;
    // Alex's likes are all cluster 0, so by score alone the row would be too.
    for id in (8..=160).step_by(8) {
        feedback(&d.pool, ALEX, "movie", id, "like").await;
    }
    let cands: Vec<Candidate> = (200..=400).map(movie).collect();
    let r = run(&d, request(&[ALEX], cands, 10)).await;
    let clusters: HashSet<i64> = r.items.iter().map(|i| i.tmdb_id % 8).collect();
    assert_eq!(r.items[0].tmdb_id % 8, 0);
    assert!(
        clusters.len() >= 3,
        "ten picks span {clusters:?}: {:?}",
        ids(&r)
    );
}

#[tokio::test]
async fn same_request_same_row_and_taste_is_cached() {
    let d = db(300, 100).await;
    for id in (3..=90).step_by(3) {
        feedback(&d.pool, ALEX, "movie", id, "watched").await;
        feedback(&d.pool, SAM, "tv", id, "like").await;
    }
    feedback(&d.pool, SAM, "movie", 7, "reject").await;
    let cands = || -> Vec<Candidate> {
        let mut c: Vec<Candidate> = (100..=300).map(movie).collect();
        c.extend((1..=100).map(|i| cand(Kind::Tv, i)));
        c
    };
    let json = |r: &Ranked| serde_json::to_string(&r.items).unwrap();
    let a = run(&d, request(&[ALEX, SAM], cands(), 20)).await;
    assert_eq!(a.diag["taste_cache"], "cold");
    let (builds, fits) = (
        d.caches.tonight.builds.load(Ordering::Relaxed),
        d.caches.tonight.fits.load(Ordering::Relaxed),
    );
    assert_eq!(builds, 4, "two members, two kinds");
    let b = run(&d, request(&[ALEX, SAM], cands(), 20)).await;
    assert_eq!(b.diag["taste_cache"], "warm");
    assert_eq!(json(&a), json(&b));
    assert_eq!(d.caches.tonight.builds.load(Ordering::Relaxed), builds);
    assert_eq!(d.caches.tonight.fits.load(Ordering::Relaxed), fits);

    // A fresh process (empty caches) gives the same row.
    let fresh = Arc::new(Caches::with_year(2026));
    let c = rank(&d.pool, &fresh, request(&[ALEX, SAM], cands(), 20))
        .await
        .unwrap();
    assert_eq!(json(&a), json(&c));

    // New feedback rebuilds that member's taste, without refitting the model
    // for one more judgment.
    feedback(&d.pool, ALEX, "movie", 4, "like").await;
    let e = run(&d, request(&[ALEX, SAM], cands(), 20)).await;
    assert_eq!(e.diag["taste_cache"], "cold");
    assert_eq!(d.caches.tonight.builds.load(Ordering::Relaxed), builds + 1);
    assert_eq!(d.caches.tonight.fits.load(Ordering::Relaxed), fits);
}

/// A taste holds catalog row numbers. Told apart by address alone, a rebuilt
/// catalog that landed where an old one was freed passed for it, and the row
/// numbers pointed at other titles or past the end.
#[tokio::test]
async fn a_rebuilt_catalog_is_never_taken_for_the_old_one() {
    let d = db(120, 0).await;
    for id in (3..=60).step_by(3) {
        feedback(&d.pool, ALEX, "movie", id, "like").await;
    }
    let cands = || (61..=120).map(movie).collect::<Vec<_>>();
    run(&d, request(&[ALEX], cands(), 10)).await;
    let cat = d.caches.catalog(&d.pool, "movie", false).await.unwrap();
    assert_eq!(
        Arc::weak_count(&cat),
        1,
        "the taste must keep the catalog's address from being reused"
    );
    drop(cat);
    d.caches.catalogs.lock().unwrap().clear();
    let r = run(&d, request(&[ALEX], cands(), 10)).await;
    assert_eq!(r.diag["taste_cache"], "cold");
}

#[test]
fn requests_are_bounded() {
    let ok = request(&[ALEX], vec![movie(1)], 5);
    assert!(ok.check().is_ok());
    let mut r = ok.clone();
    r.members.clear();
    assert!(r.check().is_err());
    let mut r = ok.clone();
    r.members = vec![ALEX.into(), ALEX.into()];
    assert!(r.check().is_err());
    let mut r = ok.clone();
    r.members = vec!["nobody".into()];
    assert!(r.check().is_err());
    let mut r = ok.clone();
    r.local_hour = 24;
    assert!(r.check().is_err());
    let mut r = ok.clone();
    r.n = 0;
    assert!(r.check().is_err());
    let mut r = ok;
    r.candidates[0].tmdb_id = 0;
    assert!(r.check().is_err());
}

/// The cost budget: a warm request for 1,000 owned candidates must sit well
/// under 100 ms on a small CPU-only box. Prints what this machine measured;
/// the budget itself is only asserted in an optimized build, where the
/// number means something.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn timed_one_thousand_candidates() {
    let d = db(1400, 700).await;
    // Two members with a few hundred judgments each, as a year of plays.
    for id in 1..=400i64 {
        if id % 3 == 0 {
            feedback(&d.pool, ALEX, "movie", id, "watched").await;
        }
        if id % 4 == 0 {
            feedback(&d.pool, SAM, "movie", id, "watched").await;
        }
        if id % 5 == 0 && id <= 200 {
            feedback(&d.pool, ALEX, "tv", id, "watched").await;
            feedback(&d.pool, SAM, "tv", id, "like").await;
        }
        if id % 37 == 0 {
            feedback(&d.pool, SAM, "movie", id + 1, "dislike").await;
            feedback(&d.pool, ALEX, "movie", id + 2, "reject").await;
        }
    }
    let cands = || -> Vec<Candidate> {
        let mut c: Vec<Candidate> = (701..=1400)
            .map(|i| {
                let mut m = movie(i);
                m.added_at = Some(NOW - (i % 300) * DAY);
                m.runtime_min = Some(80.0 + (i % 90) as f64);
                m
            })
            .collect();
        c.extend((401..=700).map(|i| {
            let mut s = cand(Kind::Tv, i);
            s.runtime_min = Some(25.0 + (i % 35) as f64);
            if i % 9 == 0 {
                state(
                    &mut s,
                    ALEX,
                    MemberState {
                        started: true,
                        season: Some(1),
                        episode: Some(1 + i % 8),
                        last_played: Some(NOW - (i % 40) * DAY),
                        ..Default::default()
                    },
                );
            }
            s
        }));
        c
    };
    assert_eq!(cands().len(), 1000);
    let t = Instant::now();
    let cold = run(&d, request(&[ALEX, SAM], cands(), 20)).await;
    let cold_ms = t.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(cold.items.len(), 20);
    let mut warm: Vec<f64> = Vec::new();
    for _ in 0..41 {
        let req = request(&[ALEX, SAM], cands(), 20);
        let t = Instant::now();
        let r = run(&d, req).await;
        warm.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(r.diag["taste_cache"], "warm");
    }
    warm.sort_by(f64::total_cmp);
    let (p50, p95, max) = (warm[20], warm[38], warm[40]);
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!(
        "tonight timing ({build} build, synthetic catalog 1400 movies + 700 shows, \
         1000 candidates, room of 2): cold {cold_ms:.1} ms; warm p50 {p50:.2} ms, \
         p95 {p95:.2} ms, max {max:.2} ms over {} runs",
        warm.len()
    );
    if !cfg!(debug_assertions) {
        assert!(p50 < 100.0, "warm p50 {p50:.1} ms breaks the 100 ms budget");
    }
}

#[tokio::test]
async fn a_title_being_watched_barely_counts_against_its_viewers_taste() {
    let d = db(80, 40).await;
    // Alex watches cluster-2 shows, and is midway through one of cluster 5.
    // The taste model leaves a title's own history out, so on its own it
    // calls that show "not your kind".
    for id in [2, 10, 18, 26, 34] {
        feedback(&d.pool, ALEX, "tv", id, "watched").await;
    }
    feedback(&d.pool, ALEX, "tv", 5, "watched").await;
    let taste = |r: &Ranked, id: i64| {
        let i = r.items.iter().find(|i| i.tmdb_id == id).unwrap();
        i.parts.taste
    };
    let room = |played: Option<i64>| {
        let shows = (1..=40)
            .filter(|id| id % 8 != 2)
            .map(|id| {
                let mut c = cand(Kind::Tv, id);
                if id == 5 && played.is_some() {
                    state(
                        &mut c,
                        ALEX,
                        MemberState {
                            started: true,
                            season: Some(1),
                            episode: Some(4),
                            last_played: played,
                            ..Default::default()
                        },
                    );
                }
                c
            })
            .chain([10, 18].map(|id| cand(Kind::Tv, id)))
            .collect();
        request(&[ALEX], shows, 40)
    };
    let before = run(&d, room(None)).await;
    assert!(taste(&before, 5) < 0.0, "the case this test is about");
    let after = run(&d, room(Some(NOW - DAY))).await;
    assert!(taste(&after, 5) > 0.1 * taste(&before, 5));
    // Abandoned two years ago: the low score stands.
    let stale = run(&d, room(Some(NOW - 730 * DAY))).await;
    assert!((taste(&stale, 5) - taste(&before, 5)).abs() < 1e-6);
    // Only the started show is lifted.
    assert_eq!(taste(&before, 13), taste(&after, 13));
}
