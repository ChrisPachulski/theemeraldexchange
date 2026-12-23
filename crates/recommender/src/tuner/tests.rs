//! Whole nights over a made-up household. Every id, date and member is
//! invented to find bugs; nothing here says anything about a real one.

use std::sync::{Arc, Mutex};

use super::*;
use crate::rng::Generator;

const OWNER: &str = "local:synth-owner";
const FIRST_DAY: &str = "2030-01-01";
/// No row about a config may ever be live because of the tuner. These
/// triggers make trying an error.
const GUARD: &str = "
    CREATE TRIGGER no_config_updates BEFORE UPDATE ON model_config
      BEGIN SELECT RAISE(ABORT, 'the tuner updated model_config'); END;
    CREATE TRIGGER no_config_deletes BEFORE DELETE ON model_config
      BEGIN SELECT RAISE(ABORT, 'the tuner deleted from model_config'); END;
    CREATE TRIGGER no_live_inserts BEFORE INSERT ON model_config
      WHEN NEW.active != 0 OR NEW.challenger != 0
      BEGIN SELECT RAISE(ABORT, 'the tuner inserted a live config'); END;";

struct Home {
    dir: tempfile::TempDir,
    pool: SqlitePool,
    config: Config,
    day: u64,
    next_id: i64,
    rng: Generator,
}

fn day(n: u64) -> NaiveDate {
    plus(FIRST_DAY.parse().unwrap(), n)
}

impl Home {
    /// Two judged titles a day per kind for `days` days, the owner's `ranker`
    /// active, and the lists the gateway would have sent.
    async fn new(days: u64, seed: u64) -> Home {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exchange.db");
        let pool = crate::db::open(&path).await.unwrap();
        let p = path.display().to_string();
        let config =
            Config::from_lookup(|k| (k == "RECOMMENDER_DB_PATH").then(|| p.clone())).unwrap();
        let library: Vec<Value> = (0..30)
            .map(|i| json!({"tmdb_id": 100 + i, "title": format!("Synthetic {i}")}))
            .collect();
        for kind in KINDS {
            let body = json!({"library": library, "feedback": [], "household_rejections": []});
            household::Lists::from_score(OWNER, kind, &body)
                .remember(&pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO model_config(version, recipe, params_json, active, created_at)
             VALUES ('owners-pick', 'ranker', '{\"ridge\": 12.0}', 1, '2030-01-01')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(GUARD).execute(&pool).await.unwrap();
        let mut h = Home {
            dir,
            pool,
            config,
            day: 0,
            next_id: 10_000,
            rng: Generator::new(u128::from(seed)),
        };
        h.live(days).await;
        h
    }

    /// `days` more days of judgments, about 60% of them liked. The label is
    /// in the id: liked titles have even ones.
    async fn live(&mut self, days: u64) {
        let mut tx = self.pool.begin().await.unwrap();
        for _ in 0..days {
            for kind in KINDS {
                for _ in 0..2 {
                    self.next_id += 2;
                    let liked = self.rng.integers(10, 1)[0] < 6;
                    let id = self.next_id + i64::from(!liked);
                    sqlx::query("INSERT INTO user_feedback VALUES (?, ?, ?, ?, ?)")
                        .bind(OWNER)
                        .bind(kind)
                        .bind(id)
                        .bind(if liked { "clicked" } else { "dislike" })
                        .bind(format!("{}T19:00:00.000000+00:00", day(self.day)))
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                    sqlx::query("INSERT INTO title_features VALUES (?, ?, '{}', x'', 0, 'x')")
                        .bind(id)
                        .bind(kind)
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                }
            }
            self.day += 1;
        }
        tx.commit().await.unwrap();
    }

    async fn night(&self, engine: &Planted) -> String {
        self.try_night(engine, &AtomicBool::new(false))
            .await
            .unwrap()
    }

    async fn try_night(&self, engine: &Planted, expired: &AtomicBool) -> Result<String> {
        let live = crate::db::open_live_read_only(&self.config.db_path)
            .await
            .unwrap();
        // 03:30 after the last judged day.
        let now = day(self.day).and_hms_opt(3, 30, 0).unwrap().and_utc();
        let res = night(engine, expired, &live, &self.pool, &self.config, now).await;
        live.close().await;
        res
    }

    async fn state(&self) -> State {
        latest_state(&self.pool).await.unwrap().1
    }

    async fn statuses(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT status FROM tuner_report ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn configs(&self) -> Vec<(String, String, i64, i64)> {
        sqlx::query_as("SELECT version, recipe, active, challenger FROM model_config ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }
}

type Titles = HashSet<(&'static str, i64)>;

/// Stands in for the recipes: a config sees the label with a skill that
/// depends on its ridge alone. Records the titles each phase scored.
struct Planted {
    /// Skill when ridge is above the active 12.0; everything else has 0.4.
    firm_skill: f64,
    seen: Mutex<Vec<(String, Titles)>>,
    fail_after: Option<usize>,
    expired: Arc<AtomicBool>,
}

impl Planted {
    fn new(firm_skill: f64) -> Planted {
        Planted {
            firm_skill,
            seen: Mutex::new(Vec::new()),
            fail_after: None,
            expired: Arc::default(),
        }
    }

    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn titles(&self, calls: std::ops::Range<usize>) -> Titles {
        let seen = self.seen.lock().unwrap();
        seen[calls].iter().flat_map(|c| c.1.clone()).collect()
    }
}

impl Engine for Planted {
    async fn score(&self, cell: &CellInput, _: &str, params: &Params) -> Result<Scored> {
        if self.fail_after.is_some_and(|n| self.calls() >= n) {
            self.expired.store(true, Ordering::Relaxed);
            return Err(Error::Invalid("late".into()));
        }
        let ridge = to_f64(&params["ridge"]);
        let skill = if ridge > 12.0 { self.firm_skill } else { 0.4 };
        let judged = cell.hh.test_pos.union(&cell.hh.test_neg);
        let noise = |id: i64, salt: u64| {
            let mut g = Generator::new((id as u128) << 32 | u128::from(salt));
            (0..12)
                .map(|_| (g.next_u64() >> 11) as f64 / (1u64 << 53) as f64)
                .sum::<f64>()
                - 6.0
        };
        let scores: HashMap<i64, f64> = judged
            .map(|&id| {
                let truth = if id % 2 == 0 { skill } else { -skill };
                (id, truth + noise(id, 0) + 0.4 * noise(id, ridge.to_bits()))
            })
            .collect();
        self.seen.lock().unwrap().push((
            cell.cutoff.clone(),
            scores.keys().map(|id| (cell.kind, *id)).collect(),
        ));
        Ok(Scored {
            scores,
            ranked: Vec::new(),
            targets: HashSet::new(),
        })
    }
}

fn owners_row() -> (String, String, i64, i64) {
    ("owners-pick".into(), "ranker".into(), 1, 0)
}

#[tokio::test]
async fn a_planted_effect_is_recommended_and_nothing_goes_live() {
    // 100 days x 4 = 400 judged titles, on record before the first night.
    let mut h = Home::new(100, 1).await;
    let engine = Planted::new(1.8);
    let said = h.night(&engine).await;
    assert!(
        said.contains("`firmer`") && said.contains("beats"),
        "{said}"
    );
    assert!(
        said.contains("AUC [+") && said.contains("Nothing was switched on"),
        "{said}"
    );
    assert_eq!(h.statuses().await, [RECOMMENDED]);

    // An inactive row beside the owner's, which is untouched.
    let configs = h.configs().await;
    assert_eq!(configs.len(), 2);
    assert_eq!(configs[0], owners_row());
    assert_eq!((configs[1].2, configs[1].3), (0, 0));
    let state = h.state().await;
    let version = state.recommended.clone().unwrap();
    assert_eq!((&configs[1].0, configs[1].1.as_str()), (&version, "ranker"));
    let params: String =
        sqlx::query_scalar("SELECT params_json FROM model_config WHERE version = ?")
            .bind(&version)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    let params: Value = serde_json::from_str(&params).unwrap();
    assert_eq!(params["ridge"], 36.0, "one move from the owner's 12");

    // The report names the exact command; it works, and starts only the
    // challenger.
    let text = report(&h.pool, &h.config).await.unwrap();
    assert!(text.contains(&said), "{text}");
    let sql = text
        .split("\"BEGIN;")
        .nth(1)
        .and_then(|t| t.split('"').next())
        .unwrap();
    sqlx::raw_sql("DROP TRIGGER no_config_updates; DROP TRIGGER no_config_deletes")
        .execute(&h.pool)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("BEGIN;{sql}")))
        .execute(&h.pool)
        .await
        .unwrap();
    let configs = h.configs().await;
    assert_eq!(configs[0], owners_row());
    assert_eq!((configs[1].2, configs[1].3), (0, 1));
    let text = report(&h.pool, &h.config).await.unwrap();
    assert!(text.contains("undecided: keep it running"), "{text}");
    assert!(text.contains("No settled strip"), "{text}");

    // It stands until the owner decides: no more scoring, no more rows.
    h.live(10).await;
    let before = engine.calls();
    assert!(h.night(&engine).await.contains("waits for the owner"));
    assert_eq!((engine.calls(), h.statuses().await.len()), (before, 1));
    // Turned down: the tuner goes on, with a stricter second look, on titles
    // no run has read.
    sqlx::query("DELETE FROM model_config WHERE version = ?")
        .bind(&version)
        .execute(&h.pool)
        .await
        .unwrap();
    let said = h.night(&engine).await;
    assert!(said.contains("is being checked on titles from"), "{said}");
    let state = h.state().await;
    assert_eq!(state.looks, 1);
    assert_eq!(
        state.nominee.unwrap().since,
        day(h.day).to_string(),
        "the next window starts today"
    );
    assert_eq!(h.configs().await, [owners_row()]);
    drop(h.dir);
}

#[tokio::test]
async fn the_confirmation_reads_titles_the_search_never_saw() {
    let h = Home::new(100, 2).await;
    let engine = Planted::new(1.8);
    h.night(&engine).await;
    // Four configs in the search, two in the confirmation.
    let split = {
        let seen = engine.seen.lock().unwrap();
        // The first cutoff's cells repeat per config; the confirmation is
        // where only two configs score a cell.
        let per_cell = |i: usize| {
            seen.iter()
                .filter(|c| c.0 == seen[i].0 && c.1 == seen[i].1)
                .count()
        };
        (0..seen.len()).find(|i| per_cell(*i) == 2).unwrap()
    };
    assert!(split > 0);
    let (search, confirm) = (
        engine.titles(0..split),
        engine.titles(split..engine.calls()),
    );
    assert!(search.len() >= SEARCH_MIN && confirm.len() >= decide::CONFIRM_MIN);
    assert!(search.is_disjoint(&confirm));
    // Everything judged so far is off limits for the next confirmation.
    assert_eq!(
        h.state().await.used_through,
        Some(day(h.day + 1).to_string())
    );
}

#[tokio::test]
async fn equal_configs_leave_everything_as_it_was() {
    for seed in 0..6 {
        let mut h = Home::new(80, seed).await;
        let engine = Planted::new(0.4);
        let said = h.night(&engine).await;
        assert!(said.contains("cannot tell"), "{said}");
        // The same evidence is not scored twice.
        let calls = engine.calls();
        assert!(h.night(&engine).await.contains("nothing new"));
        assert_eq!(engine.calls(), calls);
        h.live(1).await;
        h.night(&engine).await;
        assert_eq!(h.configs().await, [owners_row()]);
    }
}

#[tokio::test]
async fn a_thin_history_says_how_much_is_missing() {
    let h = Home::new(8, 3).await;
    let engine = Planted::new(1.8);
    let said = h.night(&engine).await;
    assert!(
        said.starts_with("cannot tell yet: 32 judged titles") && said.contains("about 140 needed"),
        "{said}"
    );
    assert_eq!(engine.calls(), 0, "counting costs no scoring");
    assert_eq!(h.statuses().await, [CANNOT_TELL]);
    let text = report(&h.pool, &h.config).await.unwrap();
    assert!(text.contains(&said) && !text.contains("sqlite3"), "{text}");
}

// A confirmation waits for its fixed size without a peek, and is spent by one
// look.
#[tokio::test]
async fn waiting_nights_only_count() {
    let mut h = Home::new(100, 4).await;
    let engine = Planted::new(1.8);
    h.night(&engine).await;
    sqlx::raw_sql("DROP TRIGGER no_config_deletes; DELETE FROM model_config WHERE active = 0")
        .execute(&h.pool)
        .await
        .unwrap();
    h.live(1).await;
    assert!(h.night(&engine).await.contains("is being checked"));
    let needed = h.state().await.nominee.unwrap().needed;
    let calls = engine.calls();
    let mut nights = 0;
    while engine.calls() == calls {
        h.live(1).await;
        let said = h.night(&engine).await;
        nights += 1;
        assert!(nights < 100, "{said}");
        if engine.calls() == calls {
            assert!(said.contains(&format!("about {needed} needed")), "{said}");
            assert!(!said.contains('['), "no interval before the look: {said}");
        }
    }
    assert!(nights * 4 >= needed, "{nights} nights for {needed} titles");
    let state = h.state().await;
    assert_eq!((state.looks, state.nominee.is_none()), (2, true));
}

#[tokio::test]
async fn an_owners_activation_survives_and_restarts_the_budget() {
    let mut h = Home::new(100, 5).await;
    let engine = Planted::new(1.8);
    h.night(&engine).await;
    let used = h.state().await.used_through.unwrap();
    // One connection: another's cached schema would still hold the triggers.
    let mut conn = h.pool.acquire().await.unwrap();
    sqlx::raw_sql(
        "DROP TRIGGER no_config_updates;
         DROP TRIGGER no_config_deletes;
         DROP TRIGGER no_live_inserts;
         UPDATE model_config SET active = 0;
         INSERT INTO model_config(version, recipe, params_json, active, created_at)
           VALUES ('owners-second', 'fused', '{}', 1, '2030-05-01');",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::raw_sql(GUARD).execute(&mut *conn).await.unwrap();
    drop(conn);
    // `fused` has no ridge of its own: the planted engine only meets its
    // candidate, so hand it one that answers for both.
    struct Either(Planted);
    impl Engine for Either {
        async fn score(&self, cell: &CellInput, recipe: &str, p: &Params) -> Result<Scored> {
            let mut p = p.clone();
            let ridge = if recipe == "ranker" { 30.0 } else { 1.0 };
            p.insert("ridge".into(), Param::Float(ridge));
            self.0.score(cell, recipe, &p).await
        }
    }
    let either = Either(Planted::new(1.8));
    for _ in 0..60 {
        h.live(1).await;
        let live = crate::db::open_live_read_only(&h.config.db_path)
            .await
            .unwrap();
        let now = day(h.day).and_hms_opt(3, 30, 0).unwrap().and_utc();
        let no = AtomicBool::new(false);
        night(&either, &no, &live, &h.pool, &h.config, now)
            .await
            .unwrap();
        live.close().await;
        let configs = h.configs().await;
        let active: Vec<&str> = configs
            .iter()
            .filter(|c| c.2 == 1)
            .map(|c| c.0.as_str())
            .collect();
        assert_eq!(active, ["owners-second"]);
        assert!(configs.iter().all(|c| c.3 == 0));
        let state = h.state().await;
        assert!(state.used_through.unwrap() >= used);
        if state.recommended.is_some() {
            assert_eq!(state.looks, 1, "a new active config, a new budget");
            return;
        }
    }
    panic!("never recommended: {:?}", h.statuses().await);
}

#[tokio::test]
async fn running_out_of_time_spends_nothing() {
    let mut h = Home::new(100, 6).await;
    let mut engine = Planted::new(1.8);
    engine.fail_after = Some(5);
    let expired = engine.expired.clone();
    let said = h.try_night(&engine, &expired).await.unwrap();
    assert!(said.contains("did not finish"), "{said}");
    let state = h.state().await;
    assert_eq!((state.looks, state.used_through), (0, None));
    // Not again on the same evidence; again on more.
    assert!(h.night(&engine).await.contains("nothing new"));
    h.live(1).await;
    assert!(h.night(&Planted::new(1.8)).await.contains("beats"));
    // Any other failure is an error, not a report.
    h.live(1).await;
    sqlx::raw_sql("DROP TRIGGER no_config_deletes; DELETE FROM model_config WHERE active = 0")
        .execute(&h.pool)
        .await
        .unwrap();
    engine.fail_after = Some(0);
    let rows = h.statuses().await.len();
    assert!(h.try_night(&engine, &AtomicBool::new(false)).await.is_err());
    assert_eq!(h.statuses().await.len(), rows);
}

#[test]
fn candidates_are_a_short_fixed_list_of_single_moves() {
    let names = |active: &str, params: &Params, prior: bool| -> Vec<&'static str> {
        candidates(active, params, prior)
            .iter()
            .map(|c| c.name)
            .collect()
    };
    let none = Params::new();
    assert_eq!(
        names("ranker", &none, false),
        ["looser", "firmer", "varied"]
    );
    assert_eq!(
        names("ranker", &none, true),
        ["looser", "firmer", "varied", "public-prior"]
    );
    assert_eq!(
        names("ranker_prior", &none, true),
        ["looser", "firmer", "varied", "no-prior", "prior-looser"]
    );
    for old in ["fused", "mmr_diverse", "baseline_cosine"] {
        assert_eq!(names(old, &none, false), ["ranker"]);
        assert_eq!(names(old, &none, true), ["ranker", "public-prior"]);
    }
    // The owner's own settings carry over; one thing moves.
    let mine: Params = [
        ("ridge".to_string(), Param::Float(6.0)),
        ("kids_genre_cap".to_string(), Param::Float(0.1)),
    ]
    .into();
    for c in candidates("ranker", &mine, true) {
        assert_eq!(c.params["kids_genre_cap"], Param::Float(0.1), "{}", c.name);
        let ridge = match c.name {
            "looser" => 2.0,
            "firmer" => 18.0,
            _ => 6.0,
        };
        assert_eq!(c.params["ridge"], Param::Float(ridge), "{}", c.name);
    }
    // At the bound there is nothing to move.
    let maxed: Params = [
        ("calibration".to_string(), Param::Float(1.0)),
        ("redundancy".to_string(), Param::Float(1.0)),
    ]
    .into();
    assert_eq!(names("ranker", &maxed, false), ["looser", "firmer"]);
}

// Nothing in the job can reach another machine: it names no client, URL or
// subprocess. Raw sockets are banned everywhere by fetch's no_bypass test.
#[test]
fn the_tuner_makes_no_network_call() {
    for (name, src) in [
        ("tuner.rs", include_str!("../tuner.rs")),
        ("decide.rs", include_str!("decide.rs")),
        ("household.rs", include_str!("../household.rs")),
        ("rolling_eval.rs", include_str!("../rolling_eval.rs")),
        ("replay_eval.rs", include_str!("../replay_eval.rs")),
    ] {
        for word in [
            "reqwest",
            "hyper",
            "TcpStream",
            "emerald_fetch",
            "http://",
            "https://",
            "Command::new",
            "tmdb::",
        ] {
            assert!(!src.contains(word), "{name} mentions {word}");
        }
    }
}

// --- the real recipes -------------------------------------------------------------

/// A catalog of `n` titles per kind and `judged` of them judged, two a day.
/// The household likes one half of the embedding space.
async fn real_home(n: i64, judged: i64) -> (tempfile::TempDir, SqlitePool, Config) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("exchange.db");
    let pool = crate::db::open(&path).await.unwrap();
    let p = path.display().to_string();
    let config = Config::from_lookup(|k| match k {
        "RECOMMENDER_DB_PATH" => Some(p.clone()),
        "RECOMMENDER_DEFAULT_RECIPE" => Some("ranker".into()),
        _ => None,
    })
    .unwrap();
    let mut g = Generator::new(9);
    let today = Utc::now().date_naive();
    let mut tx = pool.begin().await.unwrap();
    for kind in KINDS {
        for id in 1..=n {
            let v: Vec<f32> = (0..crate::db::EMBED_DIM)
                .map(|_| (g.next_u64() >> 40) as f32 / (1u64 << 24) as f32 - 0.5)
                .collect();
            sqlx::query(
                "INSERT INTO titles(tmdb_id, kind, title, year, release_date, vote_average,
                                    vote_count, popularity, status, adult, original_language, fetched_at)
                 VALUES (?, ?, ?, ?, ?, 6.5, ?, ?, 'Released', 0, 'en', '2030-01-01')",
            )
            .bind(id)
            .bind(kind)
            .bind(format!("Synthetic {kind} {id}"))
            .bind(1980 + id % 45)
            .bind(format!("{}-01-01", 1980 + id % 45))
            .bind(100 + id % 900)
            .bind((id % 97) as f64)
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query("INSERT INTO title_genres VALUES (?, ?, ?)")
                .bind(id)
                .bind(kind)
                .bind(20 + id % 15)
                .execute(&mut *tx)
                .await
                .unwrap();
            for k in 0..8 {
                sqlx::query("INSERT INTO title_cast VALUES (?, ?, ?, 'x', ?)")
                    .bind(id)
                    .bind(kind)
                    .bind((id * 31 + k * 977) % (n / 2 + 1) + k * 1_000_000)
                    .bind(k)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO title_keywords VALUES (?, ?, ?, 'x')")
                    .bind(id)
                    .bind(kind)
                    .bind((id * 17 + k * 131) % 5000 + k * 10_000)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            sqlx::query("INSERT INTO title_features VALUES (?, ?, '{}', ?, ?, '2030-01-01')")
                .bind(id)
                .bind(kind)
                .bind(crate::db::serialize_f32(&v))
                .bind(crate::db::EMBED_DIM as i64)
                .execute(&mut *tx)
                .await
                .unwrap();
            if id <= judged {
                let at = today - Days::new(2 + ((judged - id) / 2) as u64);
                sqlx::query("INSERT INTO user_feedback VALUES (?, ?, ?, ?, ?)")
                    .bind(OWNER)
                    .bind(kind)
                    .bind(id)
                    .bind(if v[0] > -0.1 { "added" } else { "dislike" })
                    .bind(format!("{at}T19:00:00.000000+00:00"))
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
        }
    }
    tx.commit().await.unwrap();
    for kind in KINDS {
        let library: Vec<Value> = (judged + 1..=judged + 300.min(n / 4))
            .map(|id| json!({"tmdb_id": id, "title": format!("Synthetic {kind} {id}")}))
            .collect();
        household::Lists::from_score(OWNER, kind, &json!({"library": library, "feedback": []}))
            .remember(&pool)
            .await
            .unwrap();
    }
    (dir, pool, config)
}

#[tokio::test]
async fn the_real_recipes_replay_from_the_live_database() {
    let (_dir, pool, config) = real_home(260, 90).await;
    sqlx::raw_sql(GUARD).execute(&pool).await.unwrap();
    let serving = Caches::default();
    let said = run(&pool, &config, &serving).await.unwrap();
    assert!(said.contains("cannot tell"), "{said}");
    let (id, state) = latest_state(&pool).await.unwrap();
    assert_eq!(id, 1);
    assert_eq!(state.judged, 180);
    assert!(state.searched >= SEARCH_MIN, "it searched: {state:?}");
    let configs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_config")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(configs, 0, "no active row is seeded either");
    assert!(
        run(&pool, &config, &serving)
            .await
            .unwrap()
            .contains("nothing new")
    );

    // The older recipes can be the active config too.
    for old in ["mmr_diverse", "baseline_cosine", "fused"] {
        let engine = Paced::new(&pool, &serving, BUDGET, 0.0);
        let record = Record::load(&pool, OWNER).await.unwrap().unwrap();
        let t = record.first.to_string();
        let cell = CellInput {
            kind: "movie",
            cutoff: plus(record.first, 20).to_string(),
            end: OPEN.into(),
            hh: record
                .all
                .household("movie", &plus(record.first, 20).to_string(), OPEN),
        };
        assert!(cell.hh.library.len() > 50, "{t}");
        let s = engine.score(&cell, old, &Params::new()).await.unwrap();
        let judged = cell.hh.test_pos.len() + cell.hh.test_neg.len();
        assert_eq!(s.scores.len(), judged, "{old}");
    }

    // An engine out of time says so.
    let late = Paced::new(&pool, &serving, Duration::ZERO, 0.0);
    let record = Record::load(&pool, OWNER).await.unwrap().unwrap();
    let hh = record.all.household("movie", "2000-01-01", OPEN);
    let cell = CellInput {
        kind: "movie",
        cutoff: "2000-01-01".into(),
        end: OPEN.into(),
        hh,
    };
    assert!(late.score(&cell, "ranker", &Params::new()).await.is_err());
    assert!(late.expired.load(Ordering::Relaxed));
}

/// `cargo test --release -p recommender -- --ignored --nocapture night_at_scale`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a minute or more; measures a night on a catalog of production size"]
async fn night_at_scale() {
    let titles = 60_000;
    let (_dir, pool, config) = real_home(titles, 400).await;
    let serving = Arc::new(Caches::default());
    for kind in KINDS {
        serving.catalog(&pool, kind, false).await.unwrap();
    }
    // What a request would feel: how late a 5 ms timer and a small read are.
    let stop = Arc::new(AtomicBool::new(false));
    let probe = tokio::spawn({
        let (pool, stop) = (pool.clone(), stop.clone());
        async move {
            let mut worst = Duration::ZERO;
            while !stop.load(Ordering::Relaxed) {
                let t = Instant::now();
                tokio::time::sleep(Duration::from_millis(5)).await;
                let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_config")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                worst = worst.max(t.elapsed());
            }
            worst
        }
    });
    let cpu = || {
        let s = std::fs::read_to_string("/proc/self/stat").unwrap();
        let f: Vec<u64> = s
            .rsplit(')')
            .next()
            .unwrap()
            .split_whitespace()
            .skip(11)
            .take(2)
            .map(|x| x.parse().unwrap())
            .collect();
        (f[0] + f[1]) as f64 / 100.0
    };
    let (t, c) = (Instant::now(), cpu());
    let said = run(&pool, &config, &serving).await.unwrap();
    let (wall, used) = (t.elapsed(), cpu() - c);
    stop.store(true, Ordering::Relaxed);
    println!(
        "{titles} titles a kind: {:.1} s wall, {used:.1} s cpu, slowest probe {:?}: {said}",
        wall.as_secs_f64(),
        probe.await.unwrap()
    );
}
