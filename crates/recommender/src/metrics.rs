//! Funnel metrics (`app/metrics.py`): impressions -> clicked / added plus dot
//! feedback over a rolling window, with Wilson 95% intervals and sample sizes,
//! split by model_version and by interleaving arm. Read-only over rec_log and
//! rec_outcomes.

use serde_json::{Value, json};
use sqlx::SqlitePool;

pub const WINDOW_DAYS_DEFAULT: i64 = 30;
pub const WINDOW_DAYS_MAX: i64 = 365;

/// 95% Wilson score interval, clamped to [0, 1]. The operations run in the
/// Python order so the floats come out bit for bit.
pub fn wilson_interval(successes: i64, total: i64) -> (f64, f64) {
    if total <= 0 {
        return (0.0, 0.0);
    }
    let (s, t, z) = (successes as f64, total as f64, 1.96_f64);
    let p = s / t;
    let z2 = z * z;
    let denom = 1.0 + z2 / t;
    let center = (p + z2 / (2.0 * t)) / denom;
    let margin = (z * ((p * (1.0 - p) + z2 / (4.0 * t)) / t).sqrt()) / denom;
    // Python max(0.0, x) / min(1.0, x): the first argument unless x beats it.
    let (lo, hi) = (center - margin, center + margin);
    (
        if lo > 0.0 { lo } else { 0.0 },
        if hi < 1.0 { hi } else { 1.0 },
    )
}

fn rate(successes: i64, total: i64) -> Value {
    let (lo, hi) = wilson_interval(successes, total);
    json!({
        "n": successes,
        "d": total,
        "rate": if total > 0 { successes as f64 / total as f64 } else { 0.0 },
        "ci95": [lo, hi],
    })
}

pub fn clamp_window_days(window_days: i128) -> i64 {
    window_days.clamp(1, WINDOW_DAYS_MAX as i128) as i64
}

/// The funnel's outcomes, as (rec_outcomes.outcome, metric key).
const OUTCOMES: [(&str, &str); 5] = [
    ("added", "added_rate"),
    ("clicked", "click_rate"),
    ("liked", "like_rate"),
    ("disliked", "dislike_rate"),
    ("rejected", "veto_rate"),
];
const ADDED: usize = 0;
const CLICKED: usize = 1;
const LIKED: usize = 2;
const REJECTED: usize = 4;

/// One in-window rec_log row with its in-window outcomes.
#[derive(Clone, Debug, Default)]
struct Pick {
    model_version: String,
    arm: Option<String>,
    impression_id: Option<String>,
    /// The client reported the card visible (seen_at).
    seen: bool,
    outcome: [bool; OUTCOMES.len()],
    /// The outcome was matched by impression id, not by last-touch.
    exact: [bool; OUTCOMES.len()],
}

impl Pick {
    fn any_outcome(&self) -> bool {
        self.outcome.iter().any(|o| *o)
    }
}

/// Counts of one slice of picks. The denominator is the picks the household
/// actually saw when the slice has visibility data (a seen report on any
/// impression-id row): then only impression-id rows that were reported seen,
/// or that drew an outcome, count, and rows from before impression ids are
/// left out. Without visibility data it is every served row, as before.
struct Slice {
    served: i64,
    seen: i64,
    by_seen: bool,
    denominator: i64,
    successes: [i64; OUTCOMES.len()],
    legacy_rows: i64,
    legacy_attributed: i64,
}

impl Slice {
    fn of<'a>(picks: impl Iterator<Item = &'a Pick> + Clone) -> Slice {
        let count = |f: &dyn Fn(&Pick) -> bool| picks.clone().filter(|p| f(p)).count() as i64;
        let by_seen = picks.clone().any(|p| p.impression_id.is_some() && p.seen);
        let counted =
            |p: &Pick| !by_seen || (p.impression_id.is_some() && (p.seen || p.any_outcome()));
        let mut successes = [0; OUTCOMES.len()];
        for (i, s) in successes.iter_mut().enumerate() {
            *s = count(&|p| counted(p) && p.outcome[i]);
        }
        Slice {
            served: count(&|_| true),
            seen: count(&|p| p.seen),
            by_seen,
            denominator: count(&counted),
            successes,
            legacy_rows: count(&|p| p.impression_id.is_none()),
            legacy_attributed: picks
                .clone()
                .map(|p| {
                    (0..OUTCOMES.len())
                        .filter(|&i| p.outcome[i] && !p.exact[i])
                        .count()
                })
                .sum::<usize>() as i64,
        }
    }

    fn metrics(&self) -> Value {
        let mut m = serde_json::Map::new();
        for (i, (_, key)) in OUTCOMES.iter().enumerate() {
            m.insert((*key).into(), rate(self.successes[i], self.denominator));
        }
        Value::Object(m)
    }

    fn json(&self, label: (&str, &str)) -> Value {
        json!({
            label.0: label.1,
            "served": self.served,
            "seen": self.seen,
            "denominator": if self.by_seen { "seen" } else { "served" },
            "impressions": self.denominator,
            "metrics": self.metrics(),
            // Rows logged without an impression id (left out of a "seen"
            // denominator), and outcomes credited by last-touch.
            "legacy_rows": self.legacy_rows,
            "legacy_attributed_outcomes": self.legacy_attributed,
        })
    }
}

/// Newcombe's hybrid score interval for `b - a`, from each rate's Wilson
/// interval. None when either side has no impressions.
pub fn rate_difference(a: (i64, i64), b: (i64, i64)) -> Option<(f64, f64, f64)> {
    if a.1 <= 0 || b.1 <= 0 {
        return None;
    }
    let (pa, pb) = (a.0 as f64 / a.1 as f64, b.0 as f64 / b.1 as f64);
    let ((la, ua), (lb, ub)) = (wilson_interval(a.0, a.1), wilson_interval(b.0, b.1));
    let diff = pb - pa;
    let lo = diff - ((pb - lb).powi(2) + (ua - pa).powi(2)).sqrt();
    let hi = diff + ((ub - pb).powi(2) + (pa - la).powi(2)).sqrt();
    Some((diff, lo.max(-1.0), hi.min(1.0)))
}

/// Arm "b" against arm "a" over the interleaved picks: the difference in
/// add / click / veto rates with a 95% interval, and how many interleaved
/// impressions each arm won (more of its picks clicked, added or liked).
fn arm_comparison(picks: &[Pick]) -> Value {
    let arm = |name: &'static str| {
        picks
            .iter()
            .filter(move |p| p.impression_id.is_some() && p.arm.as_deref() == Some(name))
    };
    let (a, b) = (Slice::of(arm("a")), Slice::of(arm("b")));
    if a.served == 0 || b.served == 0 {
        return Value::Null;
    }
    let mut difference = serde_json::Map::new();
    for i in [ADDED, CLICKED, REJECTED] {
        let d = rate_difference(
            (a.successes[i], a.denominator),
            (b.successes[i], b.denominator),
        );
        difference.insert(
            OUTCOMES[i].1.into(),
            match d {
                Some((diff, lo, hi)) => json!({ "b_minus_a": diff, "ci95": [lo, hi] }),
                None => Value::Null,
            },
        );
    }
    // Credit per impression: positive outcomes on each arm's own picks.
    let mut credit: std::collections::BTreeMap<&str, (i64, i64)> = Default::default();
    for p in picks {
        let (Some(id), Some(arm)) = (p.impression_id.as_deref(), p.arm.as_deref()) else {
            continue;
        };
        let won = (p.outcome[ADDED] || p.outcome[CLICKED] || p.outcome[LIKED]) as i64;
        let c = credit.entry(id).or_default();
        match arm {
            "a" => c.0 += won,
            _ => c.1 += won,
        }
    }
    let wins =
        |f: &dyn Fn(i64, i64) -> bool| credit.values().filter(|c| f(c.0, c.1)).count() as i64;
    let (a_wins, b_wins) = (wins(&|a, b| a > b), wins(&|a, b| b > a));
    json!({
        "a": a.json(("arm", "a")),
        "b": b.json(("arm", "b")),
        "difference": difference,
        "preference": {
            "impressions": credit.len(),
            "a_wins": a_wins,
            "b_wins": b_wins,
            "ties": wins(&|a, b| a == b && a > 0),
            "no_engagement": wins(&|a, b| a == 0 && b == 0),
            // b's share of the decided impressions; 0.5 inside the interval
            // means no preference shown yet.
            "b_win_share": rate(b_wins, a_wins + b_wins),
        },
    })
}

/// rec_log id, model_version, arm, impression_id, seen, outcome, exact: one
/// row per outcome of a pick, or one with no outcome.
type Row = (
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
    Option<bool>,
);

async fn load_picks(pool: &SqlitePool, win: &str) -> sqlx::Result<Vec<Pick>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT r.id, r.model_version, r.arm, r.impression_id, r.seen_at IS NOT NULL,
                o.outcome, o.via_impression
           FROM rec_log r
           LEFT JOIN rec_outcomes o
             ON o.rec_id = r.id AND datetime(o.ts) >= datetime('now', ?)
           WHERE datetime(r.ts) >= datetime('now', ?)
           ORDER BY r.id",
    )
    .bind(win)
    .bind(win)
    .fetch_all(pool)
    .await?;
    Ok(picks_of(rows))
}

/// Rows ordered by rec_log id, gathered into one pick each.
fn picks_of(rows: Vec<Row>) -> Vec<Pick> {
    let mut picks: Vec<Pick> = Vec::new();
    let mut last = None;
    for (id, model_version, arm, impression_id, seen, outcome, exact) in rows {
        if last != Some(id) {
            last = Some(id);
            picks.push(Pick {
                model_version: model_version.unwrap_or_default(),
                arm,
                impression_id,
                seen,
                ..Default::default()
            });
        }
        let pick = picks.last_mut().expect("just pushed");
        if let Some(i) = outcome.and_then(|o| OUTCOMES.iter().position(|(name, _)| *name == o)) {
            pick.outcome[i] = true;
            pick.exact[i] = exact.unwrap_or(false);
        }
    }
    picks
}

/// Hours after a strip was served in which its outcomes still count for the
/// interleaving trial.
pub const TRIAL_SETTLE_HOURS: i64 = 24;

/// Arm "b" (the challenger) against arm "a" (the active config) over the whole
/// trial of exactly this pair of versions: `arm_comparison`'s object, or null
/// when they have shared no strip yet. A strip counts once, when it has
/// settled: it is at least TRIAL_SETTLE_HOURS old, and only outcomes from
/// those hours count. Each strip's result is then final, which the stopping
/// rule that reads this needs (see `crate::tuner`).
pub async fn challenger_trial(
    pool: &SqlitePool,
    active: &str,
    challenger: &str,
) -> sqlx::Result<Value> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT r.id, r.model_version, r.arm, r.impression_id, r.seen_at IS NOT NULL,
                o.outcome, o.via_impression
           FROM rec_log r
           LEFT JOIN rec_outcomes o
             ON o.rec_id = r.id AND datetime(o.ts) <= datetime(r.ts, ?1)
          WHERE r.arm IS NOT NULL
            AND datetime(r.ts, ?1) <= datetime('now')
            AND r.impression_id IN
                (SELECT impression_id FROM rec_log WHERE arm = 'b' AND model_version = ?2)
            AND r.impression_id NOT IN
                (SELECT impression_id FROM rec_log
                  WHERE arm = 'a' AND model_version != ?3 AND impression_id IS NOT NULL)
          ORDER BY r.id",
    )
    .bind(format!("+{TRIAL_SETTLE_HOURS} hours"))
    .bind(challenger)
    .bind(active)
    .fetch_all(pool)
    .await?;
    Ok(arm_comparison(&picks_of(rows)))
}

/// Outcomes count once per pick and outcome, and only in-window outcomes of
/// in-window impressions, so successes never exceed impressions.
///
/// The top-level `impressions` and `metrics` keep their first meaning (every
/// served row is the denominator). `overall`, `by_model_version` and `by_arm`
/// use picks the household saw wherever visibility data exists (see `Slice`).
pub async fn compute_funnel(pool: &SqlitePool, window_days: i128) -> sqlx::Result<Value> {
    let wd = clamp_window_days(window_days);
    let picks = load_picks(pool, &format!("-{wd} days")).await?;
    let impressions = picks.len() as i64;
    let by = |i: usize| picks.iter().filter(|p| p.outcome[i]).count() as i64;
    let mut metrics = serde_json::Map::new();
    for (i, (_, key)) in OUTCOMES.iter().enumerate() {
        metrics.insert((*key).into(), rate(by(i), impressions));
    }

    let overall = Slice::of(picks.iter());
    let mut versions: Vec<&str> = picks.iter().map(|p| p.model_version.as_str()).collect();
    versions.sort_unstable();
    versions.dedup();
    let by_model_version: Vec<Value> = versions
        .iter()
        .map(|v| {
            Slice::of(picks.iter().filter(|p| p.model_version == *v)).json(("model_version", v))
        })
        .collect();
    let by_arm: Vec<Value> = ["a", "b"]
        .into_iter()
        .filter(|arm| picks.iter().any(|p| p.arm.as_deref() == Some(arm)))
        .map(|arm| {
            Slice::of(picks.iter().filter(|p| p.arm.as_deref() == Some(arm))).json(("arm", arm))
        })
        .collect();

    let outcomes: i64 = (0..OUTCOMES.len()).map(by).sum();
    let mut caveats: Vec<String> = Vec::new();
    // Each caveat stays only while rows it describes are in the window.
    if overall.seen == 0 {
        caveats.push(
            "denominator: no visibility reports in this window, so every rate is over \
             served rows, which are logged at fetch and may include cards the UI never \
             rendered."
                .into(),
        );
    } else if overall.legacy_rows > 0 {
        caveats.push(format!(
            "denominator: {} of {} rows in this window were logged without an impression \
             id and carry no visibility data; a group whose denominator is \"seen\" leaves \
             them out, and the top-level metrics still count every served row.",
            overall.legacy_rows, impressions
        ));
    }
    if overall.legacy_attributed > 0 {
        caveats.push(format!(
            "attribution: {} of {} outcomes in this window were credited by \
             (sub,kind,tmdb_id) last-touch, not by impression id (rows logged before \
             impression ids, or events from a client that sent none); per-model_version \
             and per-arm splits are exact only for the rest. Each group reports its own \
             legacy_attributed_outcomes.",
            overall.legacy_attributed, outcomes
        ));
    }
    Ok(json!({
        "window_days": wd,
        "impressions": impressions,
        "seen": overall.seen,
        "metrics": metrics,
        "overall": overall.json(("scope", "all")),
        "by_model_version": by_model_version,
        "by_arm": by_arm,
        "arm_comparison": arm_comparison(&picks),
        "attribution": {
            "outcomes": outcomes,
            "by_impression_id": outcomes - overall.legacy_attributed,
            "legacy_last_touch": overall.legacy_attributed,
            "rows_without_impression_id": overall.legacy_rows,
        },
        "caveats": caveats,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // recommender/tests/test_funnel_metrics.py, case for case.
    #[test]
    fn wilson_interval_basic_properties() {
        assert_eq!(wilson_interval(0, 0), (0.0, 0.0));
        let (lo, hi) = wilson_interval(0, 100);
        assert_eq!(lo, 0.0);
        assert!(0.0 < hi && hi < 0.06);
        let (lo, hi) = wilson_interval(50, 100);
        assert!(lo > 0.0 && hi < 1.0 && lo < 0.5 && 0.5 < hi);
        assert_eq!(wilson_interval(1, 1).1, 1.0);
        let small = wilson_interval(1, 10);
        let big = wilson_interval(100, 1000);
        assert!(big.1 - big.0 < small.1 - small.0);
    }

    #[test]
    fn clamps_window_days() {
        assert_eq!(clamp_window_days(30), 30);
        assert_eq!(clamp_window_days(0), 1);
        assert_eq!(clamp_window_days(99999), 365);
    }

    async fn conn() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE rec_log (
               id INTEGER PRIMARY KEY, sub TEXT, kind TEXT, tmdb_id INTEGER,
               rank INTEGER, score REAL, provenance TEXT, model_version TEXT, ts TEXT,
               impression_id TEXT, arm TEXT, seen_at TEXT
             );
             CREATE TABLE rec_outcomes (
               rec_id INTEGER, outcome TEXT, ts TEXT,
               via_impression INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (rec_id, outcome)
             );",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn exec(pool: &SqlitePool, sql: &'static str) {
        sqlx::raw_sql(sql).execute(pool).await.unwrap();
    }

    #[tokio::test]
    async fn counts_rates_distinct_and_window() {
        let pool = conn().await;
        for i in 1..=10 {
            sqlx::query(
                "INSERT INTO rec_log(id,sub,kind,tmdb_id,ts) VALUES (?,'plex:494190801','movie',?,datetime('now','-1 day'))",
            )
            .bind(i)
            .bind(1000 + i)
            .execute(&pool)
            .await
            .unwrap();
        }
        exec(
            &pool,
            "INSERT INTO rec_log(id,sub,kind,tmdb_id,ts) VALUES (99,'plex:494190801','movie',9999,datetime('now','-400 days'));
             INSERT INTO rec_outcomes(rec_id,outcome,ts) VALUES
               (1,'added',datetime('now','-1 hour')), (2,'added',datetime('now','-1 hour')),
               (3,'clicked',datetime('now','-1 hour')), (4,'clicked',datetime('now','-1 hour')),
               (5,'clicked',datetime('now','-1 hour')), (6,'disliked',datetime('now','-1 hour')),
               (1,'clicked',datetime('now','-1 hour')), (7,'added',datetime('now','-400 days'));",
        )
        .await;
        let out = compute_funnel(&pool, 30).await.unwrap();
        assert_eq!(out["window_days"], 30);
        assert_eq!(out["impressions"], 10);
        let m = &out["metrics"];
        assert_eq!(
            (m["added_rate"]["n"].as_i64(), m["added_rate"]["d"].as_i64()),
            (Some(2), Some(10))
        );
        assert!((m["added_rate"]["rate"].as_f64().unwrap() - 0.2).abs() < 1e-9);
        assert_eq!(m["click_rate"]["n"], 4);
        assert_eq!(m["dislike_rate"]["n"], 1);
        assert_eq!(m["like_rate"]["n"], 0);
        for key in ["added_rate", "click_rate", "like_rate", "dislike_rate"] {
            let (lo, hi) = (
                m[key]["ci95"][0].as_f64().unwrap(),
                m[key]["ci95"][1].as_f64().unwrap(),
            );
            assert!(0.0 <= lo && lo <= hi && hi <= 1.0);
        }
        assert!(out["caveats"].as_array().unwrap().len() >= 2);
    }

    #[tokio::test]
    async fn zero_impressions_is_safe() {
        let out = compute_funnel(&conn().await, 7).await.unwrap();
        assert_eq!(out["impressions"], 0);
        assert_eq!(
            out["metrics"]["added_rate"],
            json!({"n": 0, "d": 0, "rate": 0.0, "ci95": [0.0, 0.0]})
        );
    }

    #[tokio::test]
    async fn counts_only_outcomes_of_in_window_impressions() {
        let pool = conn().await;
        exec(
            &pool,
            "INSERT INTO rec_log(id,sub,kind,tmdb_id,ts) VALUES
               (1,'plex:1','movie',1,datetime('now','-1 day')),
               (50,'plex:1','movie',50,datetime('now','-90 days')),
               (51,'plex:1','movie',51,datetime('now','-90 days'));
             INSERT INTO rec_outcomes(rec_id,outcome,ts) VALUES
               (50,'added',datetime('now','-1 hour')), (51,'added',datetime('now','-1 hour'));",
        )
        .await;
        let out = compute_funnel(&pool, 7).await.unwrap();
        assert_eq!(out["impressions"], 1);
        assert_eq!(out["metrics"]["added_rate"]["n"], 0);
    }

    #[test]
    fn rate_difference_properties() {
        assert_eq!(rate_difference((1, 0), (1, 10)), None);
        assert_eq!(rate_difference((1, 10), (1, 0)), None);
        let (diff, lo, hi) = rate_difference((10, 100), (10, 100)).unwrap();
        assert!(diff.abs() < 1e-12 && lo < 0.0 && hi > 0.0);
        // A big, well-sampled gap excludes zero; the same gap on a handful does not.
        let (diff, lo, hi) = rate_difference((100, 1000), (300, 1000)).unwrap();
        assert!((diff - 0.2).abs() < 1e-12 && lo > 0.0 && hi < 1.0 && lo < diff && diff < hi);
        let (_, lo, hi) = rate_difference((1, 10), (3, 10)).unwrap();
        assert!(lo < 0.0 && hi > 0.0);
        let (diff, lo, hi) = rate_difference((5, 5), (0, 5)).unwrap();
        assert!(diff == -1.0 && lo >= -1.0 && hi < 0.0);
    }

    const IMP: [&str; 3] = [
        "00000000000000000000000000000001",
        "00000000000000000000000000000002",
        "00000000000000000000000000000003",
    ];

    /// One served pick; `outcomes` are (outcome, via_impression).
    #[allow(clippy::too_many_arguments)]
    async fn pick(
        pool: &SqlitePool,
        id: i64,
        version: &str,
        impression: Option<&str>,
        arm: Option<&str>,
        seen: bool,
        outcomes: &[(&str, i64)],
    ) {
        sqlx::query(
            "INSERT INTO rec_log(id, sub, kind, tmdb_id, model_version, ts, impression_id, arm, seen_at)
               VALUES (?, 'plex:1', 'movie', ?, ?, datetime('now', '-1 day'), ?, ?,
                       CASE WHEN ? THEN datetime('now', '-1 day') END)",
        )
        .bind(id)
        .bind(1000 + id)
        .bind(version)
        .bind(impression)
        .bind(arm)
        .bind(seen)
        .execute(pool)
        .await
        .unwrap();
        for (outcome, via) in outcomes {
            sqlx::query(
                "INSERT INTO rec_outcomes(rec_id, outcome, ts, via_impression)
                   VALUES (?, ?, datetime('now', '-1 hour'), ?)",
            )
            .bind(id)
            .bind(outcome)
            .bind(via)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    fn group<'a>(out: &'a Value, list: &str, key: &str, name: &str) -> &'a Value {
        out[list]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g[key] == name)
            .unwrap_or_else(|| panic!("no {name} in {list}"))
    }

    #[tokio::test]
    async fn model_versions_split_over_what_was_seen() {
        let pool = conn().await;
        // v1: four tracked picks, three seen (one added, one vetoed), and one
        // never reported visible. v2: tracked but no visibility data at all.
        pick(&pool, 1, "v1", Some(IMP[0]), None, true, &[("added", 1)]).await;
        pick(&pool, 2, "v1", Some(IMP[0]), None, true, &[("rejected", 1)]).await;
        pick(&pool, 3, "v1", Some(IMP[0]), None, true, &[]).await;
        pick(&pool, 4, "v1", Some(IMP[0]), None, false, &[]).await;
        pick(&pool, 5, "v2", Some(IMP[1]), None, false, &[("clicked", 1)]).await;
        pick(&pool, 6, "v2", Some(IMP[1]), None, false, &[]).await;
        let out = compute_funnel(&pool, 30).await.unwrap();

        let v1 = group(&out, "by_model_version", "model_version", "v1");
        assert_eq!(v1["denominator"], "seen");
        assert_eq!(
            (v1["served"].as_i64(), v1["seen"].as_i64()),
            (Some(4), Some(3))
        );
        assert_eq!(v1["metrics"]["added_rate"], rate(1, 3));
        assert_eq!(v1["metrics"]["veto_rate"], rate(1, 3));
        assert_eq!(v1["metrics"]["click_rate"], rate(0, 3));
        let v2 = group(&out, "by_model_version", "model_version", "v2");
        assert_eq!(v2["denominator"], "served");
        assert_eq!(v2["metrics"]["click_rate"], rate(1, 2));

        // The first-version shape is untouched: every served row counts.
        assert_eq!(out["impressions"], 6);
        assert_eq!(out["metrics"]["added_rate"], rate(1, 6));
        assert_eq!(out["metrics"]["veto_rate"], rate(1, 6));
        // Every row has an id, every outcome was matched by one, and there is
        // visibility data: neither caveat applies any more.
        assert_eq!(out["caveats"], json!([]));
        assert_eq!(out["attribution"]["legacy_last_touch"], 0);
    }

    #[tokio::test]
    async fn an_outcome_counts_as_seen_and_legacy_rows_are_named() {
        let pool = conn().await;
        // Seen-basis group: a click on a card whose visibility report was lost
        // still counts as seen; the two legacy rows are left out and reported.
        pick(&pool, 1, "v1", Some(IMP[0]), None, true, &[]).await;
        pick(&pool, 2, "v1", Some(IMP[0]), None, false, &[("clicked", 1)]).await;
        pick(&pool, 3, "v1", None, None, false, &[("added", 0)]).await;
        pick(&pool, 4, "v1", None, None, false, &[]).await;
        // A tracked row whose outcome still came by last-touch (old client).
        pick(&pool, 5, "v1", Some(IMP[1]), None, true, &[("liked", 0)]).await;
        let out = compute_funnel(&pool, 30).await.unwrap();
        let v1 = group(&out, "by_model_version", "model_version", "v1");
        assert_eq!(v1["denominator"], "seen");
        assert_eq!(v1["impressions"], 3);
        assert_eq!(v1["metrics"]["click_rate"], rate(1, 3));
        assert_eq!(v1["metrics"]["added_rate"], rate(0, 3));
        assert_eq!(v1["metrics"]["like_rate"], rate(1, 3));
        assert_eq!(v1["legacy_rows"], 2);
        assert_eq!(v1["legacy_attributed_outcomes"], 2);
        assert_eq!(
            out["attribution"],
            json!({"outcomes": 3, "by_impression_id": 1, "legacy_last_touch": 2,
                   "rows_without_impression_id": 2})
        );
        let caveats: Vec<&str> = out["caveats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap())
            .collect();
        assert_eq!(caveats.len(), 2);
        assert!(
            caveats[0].starts_with("denominator: 2 of 5 rows"),
            "{caveats:?}"
        );
        assert!(
            caveats[1].starts_with("attribution: 2 of 3 outcomes"),
            "{caveats:?}"
        );
    }

    #[tokio::test]
    async fn arms_are_compared_on_their_own_picks() {
        let pool = conn().await;
        // Impression 0: b's pick is added, a's is vetoed -> b wins.
        pick(
            &pool,
            1,
            "va",
            Some(IMP[0]),
            Some("a"),
            true,
            &[("rejected", 1)],
        )
        .await;
        pick(
            &pool,
            2,
            "vb",
            Some(IMP[0]),
            Some("b"),
            true,
            &[("added", 1), ("clicked", 1)],
        )
        .await;
        // Impression 1: one click each -> tie.
        pick(
            &pool,
            3,
            "va",
            Some(IMP[1]),
            Some("a"),
            true,
            &[("clicked", 1)],
        )
        .await;
        pick(
            &pool,
            4,
            "vb",
            Some(IMP[1]),
            Some("b"),
            true,
            &[("clicked", 1)],
        )
        .await;
        // Impression 2: a's pick is liked -> a wins; b's was seen and ignored.
        pick(
            &pool,
            5,
            "va",
            Some(IMP[2]),
            Some("a"),
            true,
            &[("liked", 1)],
        )
        .await;
        pick(&pool, 6, "vb", Some(IMP[2]), Some("b"), true, &[]).await;
        // A strip that was not interleaved belongs to no arm.
        pick(
            &pool,
            7,
            "va",
            Some("00000000000000000000000000000009"),
            None,
            true,
            &[("added", 1)],
        )
        .await;
        let out = compute_funnel(&pool, 30).await.unwrap();

        let a = group(&out, "by_arm", "arm", "a");
        let b = group(&out, "by_arm", "arm", "b");
        assert_eq!(
            (a["served"].as_i64(), b["served"].as_i64()),
            (Some(3), Some(3))
        );
        assert_eq!(a["metrics"]["added_rate"], rate(0, 3));
        assert_eq!(a["metrics"]["click_rate"], rate(1, 3));
        assert_eq!(a["metrics"]["veto_rate"], rate(1, 3));
        assert_eq!(a["metrics"]["like_rate"], rate(1, 3));
        assert_eq!(b["metrics"]["added_rate"], rate(1, 3));
        assert_eq!(b["metrics"]["click_rate"], rate(2, 3));
        assert_eq!(b["metrics"]["veto_rate"], rate(0, 3));

        let cmp = &out["arm_comparison"];
        let diff = |key: &str| cmp["difference"][key]["b_minus_a"].as_f64().unwrap();
        assert!((diff("added_rate") - 1.0 / 3.0).abs() < 1e-12);
        assert!((diff("click_rate") - 1.0 / 3.0).abs() < 1e-12);
        assert!((diff("veto_rate") + 1.0 / 3.0).abs() < 1e-12);
        for key in ["added_rate", "click_rate", "veto_rate"] {
            let ci = &cmp["difference"][key]["ci95"];
            let (lo, hi) = (ci[0].as_f64().unwrap(), ci[1].as_f64().unwrap());
            assert!(-1.0 <= lo && lo <= diff(key) && diff(key) <= hi && hi <= 1.0);
            // Three picks an arm settle nothing.
            assert!(lo < 0.0 && hi > 0.0, "{key}: [{lo}, {hi}]");
        }
        let p = &cmp["preference"];
        assert_eq!(
            (
                p["impressions"].as_i64(),
                p["a_wins"].as_i64(),
                p["b_wins"].as_i64()
            ),
            (Some(3), Some(1), Some(1))
        );
        assert_eq!(
            (p["ties"].as_i64(), p["no_engagement"].as_i64()),
            (Some(1), Some(0))
        );
        assert_eq!(p["b_win_share"], rate(1, 2));
        // The per-version split sees the same picks under their own versions.
        assert_eq!(
            group(&out, "by_model_version", "model_version", "vb")["metrics"]["added_rate"],
            rate(1, 3)
        );
    }

    // A strip enters the trial once, a day after it was served, with the
    // outcomes of that day: its result can never change under the reader.
    #[tokio::test]
    async fn a_trial_counts_settled_strips_of_its_own_pair() {
        let pool = conn().await;
        let strip = |n: i64, served: &'static str, versions: [&'static str; 2]| {
            let pool = pool.clone();
            async move {
                let imp = format!("{n:032x}");
                for (k, arm) in ["a", "b"].into_iter().enumerate() {
                    sqlx::query(
                        "INSERT INTO rec_log(id, sub, kind, tmdb_id, model_version, ts, impression_id, arm)
                         VALUES (?, 'plex:1', 'movie', ?, ?, datetime('now', ?), ?, ?)",
                    )
                    .bind(n * 10 + k as i64)
                    .bind(n * 10 + k as i64)
                    .bind(versions[k])
                    .bind(served)
                    .bind(&imp)
                    .bind(arm)
                    .execute(&pool)
                    .await
                    .unwrap();
                }
            }
        };
        assert_eq!(
            challenger_trial(&pool, "va", "vb").await.unwrap(),
            Value::Null
        );
        strip(1, "-400 days", ["va", "vb"]).await; // b wins, long ago
        strip(2, "-3 days", ["va", "vb"]).await; // a's click came too late
        strip(3, "-3 days", ["va", "vb"]).await; // a wins
        strip(4, "-2 hours", ["va", "vb"]).await; // not settled
        strip(5, "-3 days", ["old", "vb"]).await; // another active config
        strip(6, "-3 days", ["va", "other"]).await; // another challenger
        exec(
            &pool,
            "INSERT INTO rec_outcomes(rec_id, outcome, ts, via_impression) VALUES
               (11, 'added', datetime('now', '-400 days', '+1 hour'), 1),
               (20, 'clicked', datetime('now', '-1 day'), 1),
               (30, 'liked', datetime('now', '-3 days', '+2 hours'), 1),
               (41, 'added', datetime('now', '-1 hour'), 1),
               (51, 'added', datetime('now', '-3 days', '+1 hour'), 1),
               (61, 'added', datetime('now', '-3 days', '+1 hour'), 1);",
        )
        .await;
        let t = challenger_trial(&pool, "va", "vb").await.unwrap();
        let p = &t["preference"];
        assert_eq!(
            (
                &p["impressions"],
                &p["a_wins"],
                &p["b_wins"],
                &p["no_engagement"]
            ),
            (&json!(3), &json!(1), &json!(1), &json!(1))
        );
    }

    #[tokio::test]
    async fn no_interleaving_no_comparison() {
        let pool = conn().await;
        pick(&pool, 1, "v1", Some(IMP[0]), None, true, &[("added", 1)]).await;
        // One arm alone (its partner fell outside the window) compares nothing.
        pick(&pool, 2, "v1", Some(IMP[1]), Some("a"), true, &[]).await;
        let out = compute_funnel(&pool, 30).await.unwrap();
        assert_eq!(out["arm_comparison"], Value::Null);
        assert_eq!(out["by_arm"].as_array().unwrap().len(), 1);
    }
}
