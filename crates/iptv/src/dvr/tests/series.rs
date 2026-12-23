//! Series rules: episode identity, the expander (idempotent, deduping,
//! following the guide, moving to repeats), overrun, retention, and how the
//! planner's decisions drive the scheduler tick and the API.

use super::*;
use rules::{Episode, GuideRow, Rule, expand, normalize_title, parse_rule, save_rule};

const SHOW: &str = "show.us";

async fn channel(pool: &SqlitePool, id: i64, name: &str, epg: &str) {
    sqlx::query(
        "INSERT INTO channels (stream_id, name, epg_channel_id, epg_resolved_id, fetched_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(name)
    .bind(epg)
    .bind(epg)
    .bind(NOW)
    .execute(pool)
    .await
    .unwrap();
}

/// "20:00" is that time on 2026-06-17 (NOW is 12:00 that day); "+1 20:00" the
/// day after.
fn at(hm: &str) -> String {
    match hm.strip_prefix("+1 ") {
        Some(hm) => format!("2026-06-18T{hm}:00.000Z"),
        None => format!("2026-06-17T{hm}:00.000Z"),
    }
}

/// A guide row for "The Show" on `SHOW`, 30 minutes from `start`.
fn prog(start: &str) -> GuideRow {
    let begin = t(&at(start));
    GuideRow {
        channel_id: SHOW.into(),
        start_utc: iso(begin),
        stop_utc: iso(begin + chrono::TimeDelta::minutes(30)),
        title: Some("The Show".into()),
        ..GuideRow::default()
    }
}

fn se(start: &str, season: i64, episode: i64) -> GuideRow {
    GuideRow {
        season: Some(season),
        episode: Some(episode),
        ..prog(start)
    }
}

async fn air(pool: &SqlitePool, rows: &[GuideRow]) {
    for r in rows {
        sqlx::query(
            "INSERT INTO epg_programs (channel_id, start_utc, stop_utc, title, sub_title, season,
                episode, is_new, is_repeat, is_live, category, series_id, program_id,
                original_air_date)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&r.channel_id)
        .bind(&r.start_utc)
        .bind(&r.stop_utc)
        .bind(&r.title)
        .bind(&r.sub_title)
        .bind(r.season)
        .bind(r.episode)
        .bind(r.is_new)
        .bind(r.is_repeat)
        .bind(r.is_live)
        .bind(&r.category)
        .bind(&r.series_id)
        .bind(&r.program_id)
        .bind(&r.original_air_date)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// A sync: the guide is deleted and re-inserted.
async fn resync(pool: &SqlitePool, rows: &[GuideRow]) {
    sqlx::query("DELETE FROM epg_programs")
        .execute(pool)
        .await
        .unwrap();
    air(pool, rows).await;
}

async fn rule(pool: &SqlitePool, body: Value) -> Rule {
    // Padding and extension sent, as a client that wants them on a provider
    // channel sends them (nothing is added there by default).
    let mut base = json!({
        "title": "The Show", "channel_stream_id": 7,
        "pad_start_secs": 60, "pad_stop_secs": 180, "extend_mode": "auto",
    });
    for (k, v) in body.as_object().unwrap() {
        base[k] = v.clone();
    }
    save_rule(pool, &parse_rule(&base, None).unwrap(), t(NOW))
        .await
        .unwrap()
}

/// A database with channel 7 carrying `SHOW`.
async fn world() -> (SqlitePool, tempfile::TempDir, FakeRecorder) {
    let (pool, dir) = pool().await;
    channel(&pool, 7, "Seven", SHOW).await;
    (pool, dir, FakeRecorder::default())
}

/// (start HH:MM, status) of every recording, soonest first.
async fn slots(pool: &SqlitePool) -> Vec<(String, String)> {
    let mut rows = list(pool).await.unwrap();
    rows.sort_by(|a, b| (&a.start_utc, &a.id).cmp(&(&b.start_utc, &b.id)));
    rows.iter()
        .map(|r| (r.start_utc[11..16].to_string(), r.status.clone()))
        .collect()
}

fn starts(v: &[(String, String)]) -> Vec<&str> {
    v.iter().map(|(s, _)| s.as_str()).collect()
}

async fn set(pool: &SqlitePool, id: &str, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE dvr_recordings SET {sql} WHERE id = ?"
    )))
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

async fn at_start(pool: &SqlitePool, hm: &str) -> Recording {
    list(pool)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.start_utc == at(hm))
        .unwrap_or_else(|| panic!("no recording at {hm}"))
}

// ---- identity ----------------------------------------------------------------------------

#[test]
fn titles_normalise_to_one_key() {
    for (a, b) in [
        ("The Show", "the show"),
        ("New: The Show", "The  Show!"),
        ("The Show (New)", "THE SHOW"),
        ("Law & Order: SVU", "law order svu"),
        ("Live: The Show [Live]", "the show"),
        ("Caf\u{e9} Noir \u{1d3a}\u{1d49}\u{02b7}", "caf\u{e9} noir"),
    ] {
        assert_eq!(normalize_title(a), normalize_title(b), "{a} / {b}");
    }
    assert_ne!(normalize_title("The Show"), normalize_title("The Show 2"));
    assert_eq!(normalize_title("  !!  "), "");
}

/// The dedupe matrix: which pairs of airings are the same episode.
#[test]
fn the_same_episode_is_told_by_the_strongest_thing_both_airings_carry() {
    let base = |start: &str| Episode::of(&prog(start));
    let with = |start: &str, f: &dyn Fn(&mut GuideRow)| {
        let mut row = prog(start);
        f(&mut row);
        Episode::of(&row)
    };
    let pid = |start: &str, id: &str| with(start, &|r| r.program_id = Some(id.into()));
    let num = |start: &str, s: i64, e: i64| Episode::of(&se(start, s, e));
    let sub = |start: &str, s: &str| with(start, &|r| r.sub_title = Some(s.into()));
    let date = |start: &str, d: &str| with(start, &|r| r.original_air_date = Some(d.into()));

    // Programme id: an EP id with an episode number names the episode.
    assert!(pid("20:00", "EP012345670005").same(&pid("23:00", "EP012345670005")));
    assert!(!pid("20:00", "EP012345670005").same(&pid("23:00", "EP012345670006")));
    // A show-level id (SH, or EP...0000) names every episode: not an identity.
    assert!(!pid("20:00", "SH012345670000").same(&pid("23:00", "SH012345670000")));
    assert!(!pid("20:00", "EP012345670000").same(&pid("23:00", "EP012345670000")));
    assert!(!pid("20:00", "SH012345670000").has_identity());
    // Season/episode.
    assert!(num("20:00", 2, 5).same(&num("23:00", 2, 5)));
    assert!(!num("20:00", 2, 5).same(&num("23:00", 2, 6)));
    assert!(!num("20:00", 2, 5).same(&num("23:00", 3, 5)));
    // Sub-title, normalised.
    assert!(sub("20:00", "The Pilot").same(&sub("23:00", "the pilot!")));
    assert!(!sub("20:00", "The Pilot").same(&sub("23:00", "The Finale")));
    // Original air date.
    assert!(date("20:00", "20260617").same(&date("23:00", "20260617")));
    assert!(!date("20:00", "20260617").same(&date("23:00", "20260610")));
    // The stronger key decides when both have it, whatever the weaker says.
    let both = |start: &str, e: i64, s: &str| {
        with(start, &|r| {
            r.season = Some(1);
            r.episode = Some(e);
            r.sub_title = Some(s.into());
        })
    };
    assert!(!both("20:00", 1, "Same").same(&both("23:00", 2, "Same")));
    assert!(both("20:00", 1, "One name").same(&both("23:00", 1, "Other name")));
    // One has numbers, the other only a sub-title: nothing in common to
    // compare by, unless a weaker key is on both.
    assert!(!num("20:00", 1, 1).same(&sub("23:00", "Pilot")));
    let mixed = with("23:00", &|r| {
        r.sub_title = Some("Pilot".into());
        r.original_air_date = Some("20260617".into());
    });
    assert!(mixed.same(&sub("20:00", "Pilot")));
    assert!(mixed.same(&date("20:00", "20260617")));
    // Nothing to tell episodes by: only the same showing time is the same.
    assert!(base("20:00").same(&base("20:00")));
    assert!(!base("20:00").same(&base("23:00")));
    assert!(!base("20:00").has_identity());
    // Another series is never the same episode.
    let other = with("20:00", &|r| r.title = Some("Other Show".into()));
    assert!(!other.same(&base("20:00")));
    // Feed series ids win over titles when both sides have one.
    let series = |title: &str, id: &str| {
        with("20:00", &|r| {
            r.title = Some(title.into());
            r.series_id = Some(id.into());
        })
    };
    assert!(series("The Show", "1").same_series(&series("The Show (US)", "1")));
    assert!(!series("The Show", "1").same_series(&series("The Show", "2")));
    assert!(series("The Show", "1").same_series(&base("20:00")));
    // Keys are stable and distinct per level.
    assert_eq!(num("20:00", 2, 5).key(), "e:the show:s2e5");
    assert_eq!(pid("20:00", "EP012345670005").key(), "p:EP012345670005");
    assert_eq!(sub("20:00", "The Pilot").key(), "s:the show:the pilot");
    assert_eq!(date("20:00", "20260617").key(), "d:the show:20260617");
    assert_eq!(base("20:00").key(), format!("a:the show:{}", at("20:00")));
}

#[test]
fn rules_parse_validate_and_update() {
    let r = parse_rule(
        &json!({ "title": " The Show ", "channel_stream_id": 7 }),
        None,
    )
    .unwrap();
    assert_eq!(
        (r.title.as_str(), r.title_norm.as_str()),
        ("The Show", "the show")
    );
    assert_eq!(
        (
            r.pad_start_secs,
            r.pad_stop_secs,
            r.extend_secs,
            r.extend_mode.as_str()
        ),
        (0, 0, 3600, "never"),
        "a provider channel: no padding or extension that was not sent"
    );
    let antenna = parse_rule(
        &json!({ "title": "The Show", "channel_stream_id": crate::tuner::TUNER_ID_BASE + 5_001 }),
        None,
    )
    .unwrap();
    assert_eq!(
        (
            antenna.pad_start_secs,
            antenna.pad_stop_secs,
            antenna.extend_secs,
            antenna.extend_mode.as_str()
        ),
        (60, 180, 3600, "auto")
    );
    // An edit that does not mention them leaves a rule's own values alone.
    let sent = parse_rule(
        &json!({ "title": "x", "channel_stream_id": 7, "pad_stop_secs": 300, "extend_mode": "auto" }),
        None,
    )
    .unwrap();
    let edited = parse_rule(&json!({ "priority": 2 }), Some(&sent)).unwrap();
    assert_eq!(
        (
            edited.pad_start_secs,
            edited.pad_stop_secs,
            edited.extend_mode.as_str()
        ),
        (0, 300, "auto")
    );
    assert!(r.enabled && !r.new_only && !r.any_channel && r.keep_last.is_none());
    for (body, code) in [
        (json!({ "channel_stream_id": 7 }), "missing_title"),
        (
            json!({ "title": "!!", "channel_stream_id": 7 }),
            "missing_title",
        ),
        (json!({ "title": "x" }), "missing_channel"),
        (
            json!({ "title": "x", "channel_stream_id": 0 }),
            "invalid_channel",
        ),
        (
            json!({ "title": "x", "channel_stream_id": "abc" }),
            "invalid_channel",
        ),
        (
            json!({ "title": "x", "channel_stream_id": 7, "keep_last": 0 }),
            "invalid_keep_last",
        ),
        (
            json!({ "title": "x", "channel_stream_id": 7, "priority": 101 }),
            "invalid_priority",
        ),
        (
            json!({ "title": "x", "channel_stream_id": 7, "pad_start_secs": -1 }),
            "invalid_padding",
        ),
        (
            json!({ "title": "x", "channel_stream_id": 7, "pad_stop_secs": 3601 }),
            "invalid_padding",
        ),
        (
            json!({ "title": "x", "channel_stream_id": 7, "extend_secs": 10801 }),
            "invalid_padding",
        ),
        (
            json!({ "title": "x", "channel_stream_id": 7, "extend_mode": "x" }),
            "invalid_extend_mode",
        ),
        (
            json!({ "title": "x", "channel_stream_id": 7, "new_only": "yes" }),
            "invalid_flag",
        ),
    ] {
        assert_eq!(parse_rule(&body, None).unwrap_err(), code, "{body}");
    }
    // Any channel needs no channel; up to +180 minutes of extension.
    let any = parse_rule(
        &json!({ "title": "x", "any_channel": true, "extend_secs": 10800, "keep_last": 3 }),
        None,
    )
    .unwrap();
    assert!(any.any_channel && any.channel_stream_id.is_none());
    // An update keeps what it does not name.
    let u = parse_rule(&json!({ "new_only": true, "priority": 5 }), Some(&r)).unwrap();
    assert_eq!(
        (
            u.title.as_str(),
            u.channel_stream_id,
            u.new_only,
            u.priority
        ),
        ("The Show", Some(7), true, 5)
    );
    let u = parse_rule(&json!({ "keep_last": null }), Some(&any)).unwrap();
    assert_eq!(u.keep_last, None);
}

// ---- expansion ---------------------------------------------------------------------------

#[tokio::test]
async fn expansion_schedules_each_episode_once_on_its_earliest_airing_and_is_idempotent() {
    let (pool, _d, rec) = world().await;
    channel(&pool, 8, "Other", "other.us").await;
    air(
        &pool,
        &[
            se("20:00", 1, 1),
            se("21:00", 1, 2),
            // A repeat of episode 1, a different show, the show elsewhere.
            se("23:00", 1, 1),
            GuideRow {
                title: Some("Another Show".into()),
                ..se("22:00", 1, 1)
            },
            GuideRow {
                channel_id: "other.us".into(),
                ..se("19:00", 1, 3)
            },
            // Already over.
            se("09:00", 1, 9),
        ],
    )
    .await;
    let r = rule(&pool, json!({ "priority": 3, "pad_start_secs": 30 })).await;
    let report = expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!((report.created, report.moved, report.removed), (2, 0, 0));
    assert_eq!(starts(&slots(&pool).await), ["20:00", "21:00"]);
    let first = at_start(&pool, "20:00").await;
    assert_eq!(first.rule_id.as_deref(), Some(r.id.as_str()));
    assert_eq!(first.program_key.as_deref(), Some("e:the show:s1e1"));
    assert_eq!(
        (first.channel_stream_id, first.channel_name.as_str()),
        (7, "Seven")
    );
    assert_eq!(
        (first.pad_start_secs, first.pad_stop_secs, first.priority),
        (30, 180, 3)
    );
    assert_eq!(
        (first.season, first.episode, first.status.as_str()),
        (Some(1), Some(1), "scheduled")
    );
    // Again, and again after a sync re-inserted the same guide: nothing.
    let ids: Vec<String> = list(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    for _ in 0..2 {
        let again = expand(&pool, &rec, t(NOW)).await.unwrap();
        assert!(!again.changed(), "{again:?}");
        let rows: Vec<GuideRow> = vec![se("20:00", 1, 1), se("21:00", 1, 2), se("23:00", 1, 1)];
        resync(&pool, &rows).await;
    }
    let after: Vec<String> = list(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(after, ids);
}

#[tokio::test]
async fn an_episode_already_recorded_scheduled_or_turned_down_is_not_scheduled_again() {
    let (pool, _d, rec) = world().await;
    air(&pool, &[se("20:00", 1, 1)]).await;
    let r = rule(&pool, json!({})).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    let first = at_start(&pool, "20:00").await;
    // The guide now shows only a repeat of it, tomorrow.
    let repeat = [se("+1 20:00", 1, 1)];
    resync(&pool, &repeat).await;
    let count = || async { list(&pool).await.unwrap().len() };
    // (state of the first recording, is the repeat scheduled?)
    for (state, again) in [
        ("status = 'scheduled'", false),
        ("status = 'recording'", false),
        ("status = 'completed'", false),
        // Cancelled by hand: "not this episode".
        ("status = 'cancelled'", false),
        // It did not record: the repeat is the second chance.
        ("status = 'failed'", true),
        ("status = 'missed'", true),
        // Completed with a quarter of it missing: take the repeat.
        ("status = 'completed', partial = 1, gap_secs = 450", true),
        // Completed with a few seconds missing: good enough.
        ("status = 'completed', partial = 1, gap_secs = 5", false),
    ] {
        sqlx::query("DELETE FROM dvr_recordings WHERE id != ?")
            .bind(&first.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM dvr_rule_history")
            .execute(&pool)
            .await
            .unwrap();
        set(&pool, &first.id, "partial = 0, gap_secs = NULL").await;
        set(&pool, &first.id, state).await;
        let report = expand(&pool, &rec, t(NOW)).await.unwrap();
        assert_eq!(report.created, usize::from(again), "{state}");
        assert_eq!(count().await, 1 + usize::from(again), "{state}");
    }
    // Recorded once and since deleted (by hand or by retention): the rule's
    // history still knows it.
    set(&pool, &first.id, "status = 'completed', partial = 0").await;
    sqlx::query("DELETE FROM dvr_recordings WHERE id != ?")
        .bind(&first.id)
        .execute(&pool)
        .await
        .unwrap();
    expand(&pool, &rec, t(NOW)).await.unwrap();
    sqlx::query("DELETE FROM dvr_recordings")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(expand(&pool, &rec, t(NOW)).await.unwrap().created, 0);
    // A one-off recording of the same showing also counts.
    sqlx::query("DELETE FROM dvr_rule_history")
        .execute(&pool)
        .await
        .unwrap();
    let manual = NewRecording {
        title: "The Show".into(),
        ..input(7.0, &at("+1 20:00"), &at("+1 20:30"))
    };
    schedule(&pool, &manual, t(NOW)).await.unwrap();
    assert_eq!(expand(&pool, &rec, t(NOW)).await.unwrap().created, 0);
    // Deleting the rule takes what it scheduled and its history with it.
    assert_eq!(rules::delete_rule(&pool, &r.id).await.unwrap(), Some(0));
    assert_eq!(rules::delete_rule(&pool, &r.id).await.unwrap(), None);
}

#[tokio::test]
async fn new_only_rules_skip_repeats_and_all_rules_take_them() {
    let (pool, _d, rec) = world().await;
    let flagged = |start: &str, ep: i64, f: &dyn Fn(&mut GuideRow)| {
        let mut row = se(start, 1, ep);
        f(&mut row);
        row
    };
    air(
        &pool,
        &[
            flagged("14:00", 1, &|r| r.is_repeat = true),
            flagged("15:00", 2, &|r| r.is_new = true),
            // No flags: first aired months ago / first aired today / unknown.
            flagged("16:00", 3, &|r| {
                r.original_air_date = Some("20260101".into())
            }),
            flagged("17:00", 4, &|r| {
                r.original_air_date = Some("20260617".into())
            }),
            flagged("18:00", 5, &|_| {}),
            // New on its first showing, a repeat later: one episode.
            flagged("19:00", 6, &|r| r.is_new = true),
            flagged("22:00", 6, &|r| r.is_repeat = true),
        ],
    )
    .await;
    let r = rule(&pool, json!({ "new_only": true })).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(
        starts(&slots(&pool).await),
        ["15:00", "17:00", "18:00", "19:00"]
    );
    // The same rule recording everything.
    sqlx::query("DELETE FROM dvr_recordings")
        .execute(&pool)
        .await
        .unwrap();
    let all = parse_rule(&json!({ "new_only": false }), Some(&r)).unwrap();
    save_rule(&pool, &all, t(NOW)).await.unwrap();
    expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(
        starts(&slots(&pool).await),
        ["14:00", "15:00", "16:00", "17:00", "18:00", "19:00"]
    );
}

#[tokio::test]
async fn a_rule_changed_to_new_only_drops_the_repeats_it_had_scheduled() {
    let (pool, _d, rec) = world().await;
    let mut fresh = se("14:00", 1, 5);
    fresh.is_new = true;
    let mut old = se("15:00", 1, 2);
    old.is_repeat = true;
    // New at 16:00 with its own repeat at 22:00: one episode, wanted.
    let mut first = se("16:00", 1, 6);
    first.is_new = true;
    let mut again = se("22:00", 1, 6);
    again.is_repeat = true;
    // A repeat already being recorded is left to finish.
    let mut on_air = se("11:50", 1, 3);
    on_air.is_repeat = true;
    air(&pool, &[on_air, fresh, old, first, again]).await;
    let all = rule(&pool, json!({})).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(
        starts(&slots(&pool).await),
        ["11:50", "14:00", "15:00", "16:00"]
    );
    let running = at_start(&pool, "11:50").await;
    set(&pool, &running.id, "status = 'recording'").await;
    let only_new = parse_rule(&json!({ "new_only": true }), Some(&all)).unwrap();
    save_rule(&pool, &only_new, t(NOW)).await.unwrap();
    let report = expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!((report.removed, report.created), (1, 0), "{report:?}");
    assert_eq!(
        slots(&pool).await,
        [
            ("11:50".into(), "recording".into()),
            ("14:00".into(), "scheduled".into()),
            ("16:00".into(), "scheduled".into()),
        ]
    );
    assert!(!expand(&pool, &rec, t(NOW)).await.unwrap().changed());
    // Back to all episodes: the repeat is scheduled again.
    save_rule(&pool, &all, t(NOW)).await.unwrap();
    assert_eq!(expand(&pool, &rec, t(NOW)).await.unwrap().created, 1);
}

#[tokio::test]
async fn a_new_only_rule_takes_the_repeat_of_an_episode_it_lost() {
    // The first showing was missed (a conflict, an outage); on a short guide
    // the repeat only shows up afterwards, flagged as a repeat.
    let (pool, _d, rec) = world().await;
    let mut first = se("12:30", 1, 1);
    first.is_new = true;
    air(&pool, &[first]).await;
    rule(&pool, json!({ "new_only": true })).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    let row = at_start(&pool, "12:30").await;
    set(&pool, &row.id, "status = 'missed'").await;
    let mut repeat = se("23:00", 1, 1);
    repeat.is_repeat = true;
    // And a repeat of an episode it never tried: not wanted.
    let mut old = se("22:00", 1, 7);
    old.is_repeat = true;
    resync(&pool, &[repeat, old]).await;
    expand(&pool, &rec, t("2026-06-17T14:00:00.000Z"))
        .await
        .unwrap();
    assert_eq!(
        slots(&pool).await,
        [
            ("12:30".into(), "missed".into()),
            ("23:00".into(), "scheduled".into())
        ]
    );
}

#[tokio::test]
async fn a_rolling_short_guide_schedules_what_each_refresh_shows() {
    let (pool, _d, rec) = world().await;
    rule(&pool, json!({})).await;
    // 12 hours of guide at a time.
    resync(&pool, &[se("20:00", 1, 1)]).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(starts(&slots(&pool).await), ["20:00"]);
    // Six hours on: the guide has rolled past nothing yet, and shows more.
    resync(&pool, &[se("20:00", 1, 1), se("+1 02:00", 1, 2)]).await;
    expand(&pool, &rec, t("2026-06-17T18:00:00.000Z"))
        .await
        .unwrap();
    assert_eq!(starts(&slots(&pool).await), ["20:00", "02:00"]);
    // Later the guide no longer lists tonight's (it has rolled past it) and
    // adds the next: nothing scheduled is dropped for having left the guide.
    let later = "2026-06-17T20:10:00.000Z";
    let first = at_start(&pool, "20:00").await;
    set(&pool, &first.id, "status = 'recording'").await;
    resync(&pool, &[se("+1 02:00", 1, 2), se("+1 08:00", 1, 3)]).await;
    let report = expand(&pool, &rec, t(later)).await.unwrap();
    assert_eq!((report.created, report.removed), (1, 0));
    assert_eq!(starts(&slots(&pool).await), ["20:00", "02:00", "08:00"]);
    // An empty guide (a failed sync, a channel the feed dropped) removes
    // nothing either.
    resync(&pool, &[]).await;
    let report = expand(&pool, &rec, t(later)).await.unwrap();
    assert!(!report.changed(), "{report:?}");
}

#[tokio::test]
async fn a_moved_programme_is_followed_and_a_removed_one_is_unscheduled() {
    let (pool, _d, rec) = world().await;
    rule(&pool, json!({})).await;
    resync(&pool, &[se("20:00", 1, 1), se("21:00", 1, 2)]).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    let (one, two) = (
        at_start(&pool, "20:00").await,
        at_start(&pool, "21:00").await,
    );
    // The sync after: episode 1 moved 45 minutes and runs longer; episode 2
    // was replaced by something else in its slot.
    let mut moved = se("20:45", 1, 1);
    moved.stop_utc = at("21:30");
    let filler = GuideRow {
        title: Some("Breaking News".into()),
        ..prog("21:30")
    };
    let mut filler_early = filler.clone();
    filler_early.start_utc = at("21:00");
    filler_early.stop_utc = at("21:30");
    resync(&pool, &[moved, filler_early, filler]).await;
    let report = expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!((report.updated, report.removed, report.created), (1, 1, 0));
    // The same recording, at the new time.
    let one_now = status(&pool, &one.id).await;
    assert_eq!(
        (one_now.start_utc, one_now.stop_utc),
        (at("20:45"), at("21:30"))
    );
    assert!(get_recording(&pool, &two.id).await.unwrap().is_none());
    assert!(!expand(&pool, &rec, t(NOW)).await.unwrap().changed());
    // A programme with nothing to know it by (no episode data) that moves is
    // re-scheduled at its new time rather than followed.
    sqlx::query("DELETE FROM dvr_recordings")
        .execute(&pool)
        .await
        .unwrap();
    resync(&pool, &[prog("22:00")]).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    let news = GuideRow {
        title: Some("Breaking News".into()),
        ..prog("22:00")
    };
    resync(&pool, &[news, prog("22:30")]).await;
    let report = expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!((report.removed, report.created), (1, 1));
    assert_eq!(starts(&slots(&pool).await), ["22:30"]);
}

#[tokio::test]
async fn a_disabled_or_deleted_rule_takes_back_what_has_not_started() {
    let (pool, _d, rec) = world().await;
    let r = rule(&pool, json!({})).await;
    air(&pool, &[se("12:00", 1, 1), se("20:00", 1, 2)]).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    let on_air = at_start(&pool, "12:00").await;
    set(&pool, &on_air.id, "status = 'recording'").await;
    let off = parse_rule(&json!({ "enabled": false }), Some(&r)).unwrap();
    save_rule(&pool, &off, t(NOW)).await.unwrap();
    let report = expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(report.removed, 1);
    // What is being recorded is left to finish.
    assert_eq!(slots(&pool).await, [("12:00".into(), "recording".into())]);
    // Back on: scheduled again.
    save_rule(&pool, &r, t(NOW)).await.unwrap();
    assert_eq!(expand(&pool, &rec, t(NOW)).await.unwrap().created, 1);
    assert_eq!(rules::delete_rule(&pool, &r.id).await.unwrap(), Some(1));
    let left = list(&pool).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].rule_id, None);
}

#[tokio::test]
async fn a_rule_records_from_its_channel_or_from_any_channel_carrying_the_show() {
    let (pool, _d, rec) = world().await;
    // 7 and 9 carry the same guide id (an HD and an SD feed); 8 is another
    // network showing the series at another time.
    channel(&pool, 9, "Seven SD", SHOW).await;
    channel(&pool, 8, "Eight", "other.us").await;
    let elsewhere = GuideRow {
        channel_id: "other.us".into(),
        ..se("18:00", 1, 2)
    };
    air(&pool, &[se("20:00", 1, 1), elsewhere]).await;
    let single = rule(&pool, json!({})).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(starts(&slots(&pool).await), ["20:00"]);
    assert_eq!(at_start(&pool, "20:00").await.channel_stream_id, 7);
    // Any channel: the other network's episode too, each episode once (not
    // once per duplicate feed), on the rule's own channel where it can.
    sqlx::query("DELETE FROM dvr_recordings")
        .execute(&pool)
        .await
        .unwrap();
    let any = parse_rule(
        &json!({ "any_channel": true, "channel_stream_id": 9 }),
        Some(&single),
    )
    .unwrap();
    save_rule(&pool, &any, t(NOW)).await.unwrap();
    expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(starts(&slots(&pool).await), ["18:00", "20:00"]);
    assert_eq!(at_start(&pool, "18:00").await.channel_stream_id, 8);
    assert_eq!(at_start(&pool, "20:00").await.channel_stream_id, 9);
    assert!(!expand(&pool, &rec, t(NOW)).await.unwrap().changed());
}

#[tokio::test]
async fn a_feed_series_id_matches_whatever_the_title_says() {
    let (pool, _d, rec) = world().await;
    let id = |start: &str, title: &str, series: &str, pid: &str| GuideRow {
        title: Some(title.into()),
        series_id: Some(series.into()),
        program_id: Some(pid.into()),
        ..prog(start)
    };
    air(
        &pool,
        &[
            id("20:00", "The Show", "01234567", "EP012345670001"),
            // Retitled by the feed, same series.
            id("21:00", "The Show: Reloaded", "01234567", "EP012345670002"),
            // Same title, another series.
            id("22:00", "The Show", "07654321", "EP076543210001"),
            // A repeat by programme id.
            id("23:00", "The Show", "01234567", "EP012345670001"),
        ],
    )
    .await;
    rule(&pool, json!({ "series_id": "01234567" })).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(starts(&slots(&pool).await), ["20:00", "21:00"]);
    assert_eq!(
        at_start(&pool, "20:00").await.program_key.as_deref(),
        Some("p:EP012345670001")
    );
}

// ---- conflicts ----------------------------------------------------------------------------

#[tokio::test]
async fn a_conflicted_episode_moves_to_its_repeat_and_back_when_the_slot_frees() {
    let (pool, _d, mut rec) = world().await;
    rec.cap = Some(1);
    channel(&pool, 8, "Eight", "other.us").await;
    air(&pool, &[se("20:00", 1, 1), se("23:00", 1, 1)]).await;
    // A one-off on another channel, higher priority, over the first airing.
    let film = NewRecording {
        title: "Film".into(),
        priority: 9,
        ..input(8.0, &at("19:30"), &at("21:00"))
    };
    let film = schedule(&pool, &film, t(NOW)).await.unwrap();
    rule(&pool, json!({})).await;
    let report = expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!((report.created, report.moved), (1, 1));
    assert_eq!(starts(&slots(&pool).await), ["19:30", "23:00"]);
    let ep = at_start(&pool, "23:00").await;
    assert_eq!(ep.stop_utc, at("23:30"));
    // Settled: running it again moves nothing.
    assert!(!expand(&pool, &rec, t(NOW)).await.unwrap().changed());
    // The film is cancelled: the episode goes back to its first airing.
    cancel(&pool, &film.id, t(NOW)).await.unwrap();
    let report = expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!((report.created, report.moved), (0, 1));
    assert_eq!(status(&pool, &ep.id).await.start_utc, at("20:00"));
    assert!(!expand(&pool, &rec, t(NOW)).await.unwrap().changed());
}

#[tokio::test]
async fn with_no_repeat_the_lower_priority_loses_and_is_marked_missed_with_the_reason() {
    let (pool, _d, mut rec) = world().await;
    rec.cap = Some(1);
    let high = NewRecording {
        priority: 5,
        ..input(1.0, S11, S13)
    };
    let high = schedule(&pool, &high, t(NOW)).await.unwrap();
    let low = sched(&pool, 2, S11, "2026-06-17T12:30:00.000Z").await;
    tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(
        rec.started(),
        std::slice::from_ref(&high.id),
        "only the winner takes the tuner"
    );
    assert_eq!(status(&pool, &low.id).await.status, "scheduled");
    // Its programme ends unrecorded: missed, and it says to whom.
    tick(&pool, &rec, t("2026-06-17T12:31:00.000Z"))
        .await
        .unwrap();
    let low = status(&pool, &low.id).await;
    assert_eq!(low.status, "missed");
    assert_eq!(
        low.error,
        Some(format!("conflict: no_tuner, lost to {}", high.id))
    );
}

#[tokio::test]
async fn a_higher_priority_recording_takes_the_tuner_from_one_in_progress() {
    let (pool, _d, mut rec) = world().await;
    rec.cap = Some(1);
    let low = sched(&pool, 1, S11, S13).await;
    tick(&pool, &rec, t("2026-06-17T11:30:00.000Z"))
        .await
        .unwrap();
    assert_eq!(rec.started(), std::slice::from_ref(&low.id));
    let high = NewRecording {
        priority: 5,
        pad_start_secs: Some(0),
        ..input(2.0, NOW, "2026-06-17T12:30:00.000Z")
    };
    let high = schedule(&pool, &high, t(NOW)).await.unwrap();
    let info = tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(
        rec.stopped(),
        std::slice::from_ref(&low.id),
        "suspended, not finished"
    );
    assert_eq!(rec.started(), [low.id.clone(), high.id.clone()]);
    assert_eq!(status(&pool, &low.id).await.status, "recording");
    assert_eq!(info.active, 2);
    // The winner's window (hard stop plus 3 min) closes: the suspended one
    // resumes for the rest of its own.
    tick(&pool, &rec, t("2026-06-17T12:34:00.000Z"))
        .await
        .unwrap();
    assert_eq!(status(&pool, &high.id).await.status, "completed");
    tick(&pool, &rec, t("2026-06-17T12:34:01.000Z"))
        .await
        .unwrap();
    assert_eq!(rec.started().last(), Some(&low.id));
    assert_eq!(status(&pool, &low.id).await.status, "recording");
}

#[tokio::test]
async fn back_to_back_on_one_channel_hands_the_single_tuner_over_at_the_boundary() {
    let (pool, _d, mut rec) = world().await;
    rec.cap = Some(1);
    let first = sched(&pool, 7, S11, "2026-06-17T12:00:00.000Z").await;
    let second = sched(&pool, 7, "2026-06-17T12:00:00.000Z", S13).await;
    // 11:58: the first is on, the second's one-minute pre-roll has no tuner.
    tick(&pool, &rec, t("2026-06-17T11:59:30.000Z"))
        .await
        .unwrap();
    assert_eq!(rec.started(), std::slice::from_ref(&first.id));
    // Its end padding yields to the next programme: it runs to 12:00 sharp.
    assert_eq!(
        rec.untils.lock().unwrap().last().unwrap().1,
        "2026-06-17T12:00:00.000Z"
    );
    // 12:00: one tick finishes the first, then starts the second.
    let info = tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(rec.stopped(), std::slice::from_ref(&first.id));
    assert_eq!(rec.started(), [first.id.clone(), second.id.clone()]);
    assert_eq!(status(&pool, &first.id).await.status, "completed");
    assert_eq!(status(&pool, &second.id).await.status, "recording");
    assert_eq!(info.active, 1);
    // With a second tuner both keep their padding and overlap.
    let (pool, _d, mut rec) = world().await;
    rec.cap = Some(2);
    let first = sched(&pool, 7, S11, "2026-06-17T12:00:00.000Z").await;
    let second = sched(&pool, 7, "2026-06-17T12:00:00.000Z", S13).await;
    tick(&pool, &rec, t("2026-06-17T11:59:30.000Z"))
        .await
        .unwrap();
    assert_eq!(rec.started(), [first.id, second.id]);
    assert_eq!(rec.untils.lock().unwrap()[0].1, "2026-06-17T12:03:00.000Z");
}

#[tokio::test]
async fn the_tick_says_when_to_come_back() {
    let (pool, _d, rec) = world().await;
    // Nothing: no hurry.
    let info = tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!((info.active, info.next_due), (0, None));
    assert_eq!(next_delay(TICK_EVERY, &info, t(NOW)), TICK_EVERY);
    // Starts at 12:00:08 after its one-minute pre-roll... which is already
    // open; one starting at 12:01:10 opens in ten seconds.
    let soon = sched(&pool, 1, "2026-06-17T12:01:10.000Z", S13).await;
    let info = tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(info.next_due, Some(t("2026-06-17T12:00:10.000Z")));
    assert_eq!(
        next_delay(TICK_EVERY, &info, t(NOW)),
        Duration::from_secs(10)
    );
    assert!(rec.started().is_empty());
    // Exactly then it starts. While a tuner channel records the tick is every
    // second; a provider channel keeps the redials it always had.
    let info = tick(&pool, &rec, t("2026-06-17T12:00:10.000Z"))
        .await
        .unwrap();
    assert_eq!(rec.started(), [soon.id]);
    assert_eq!(info.active, 1);
    assert_eq!(next_delay(TICK_EVERY, &info, t(NOW)), TICK_EVERY);
    let ch = crate::tuner::TUNER_ID_BASE + 5_001;
    sched(&pool, ch, S11, S13).await;
    let info = tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!((info.active, info.antenna), (2, 1));
    assert_eq!(next_delay(TICK_EVERY, &info, t(NOW)), ACTIVE_TICK);
}

// ---- padding and overrun -------------------------------------------------------------------

#[tokio::test]
async fn sports_and_live_programmes_get_room_to_run_over() {
    let (pool, _d, rec) = world().await;
    let with = |start: &str, ep: i64, f: &dyn Fn(&mut GuideRow)| {
        let mut row = se(start, 1, ep);
        f(&mut row);
        row
    };
    air(
        &pool,
        &[
            with("14:00", 1, &|_| {}),
            with("15:00", 2, &|r| {
                r.category = Some("News|Sports event".into())
            }),
            with("16:00", 3, &|r| r.is_live = true),
        ],
    )
    .await;
    let r = rule(&pool, json!({})).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    let ext = |rows: Vec<Recording>| {
        let mut v: Vec<(String, i64)> = rows
            .into_iter()
            .map(|r| (r.start_utc[11..16].to_string(), r.extend_secs))
            .collect();
        v.sort();
        v
    };
    let hours = |a: i64, b: i64, c: i64| {
        vec![
            ("14:00".to_string(), a),
            ("15:00".to_string(), b),
            ("16:00".to_string(), c),
        ]
    };
    // auto: +60 minutes for the sports and the live one only.
    assert_eq!(ext(list(&pool).await.unwrap()), hours(0, 3600, 3600));
    assert!(at_start(&pool, "16:00").await.is_live);
    for (mode, secs, want) in [
        ("always", 10800, hours(10800, 10800, 10800)),
        ("never", 3600, hours(0, 0, 0)),
        ("auto", 5400, hours(0, 5400, 5400)),
    ] {
        sqlx::query("DELETE FROM dvr_recordings")
            .execute(&pool)
            .await
            .unwrap();
        let changed = parse_rule(
            &json!({ "extend_mode": mode, "extend_secs": secs }),
            Some(&r),
        )
        .unwrap();
        save_rule(&pool, &changed, t(NOW)).await.unwrap();
        expand(&pool, &rec, t(NOW)).await.unwrap();
        assert_eq!(ext(list(&pool).await.unwrap()), want, "{mode}");
    }
    // The capture window is the programme plus padding plus the extension.
    let game = at_start(&pool, "15:00").await;
    tick(&pool, &rec, t("2026-06-17T15:10:00.000Z"))
        .await
        .unwrap();
    let untils = rec.untils.lock().unwrap().clone();
    let until = &untils.iter().find(|(id, _)| *id == game.id).unwrap().1;
    // 15:30 + 3 min + 90 min.
    assert_eq!(until, "2026-06-17T17:03:00.000Z");
}

#[tokio::test]
async fn a_recording_follows_the_guide_when_its_programme_runs_long() {
    let (pool, _d, rec) = world().await;
    let mut game = se("12:00", 1, 1);
    game.stop_utc = at("14:00");
    game.category = Some("Sports".into());
    air(&pool, &[game.clone()]).await;
    rule(&pool, json!({ "extend_mode": "never" })).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    let row = at_start(&pool, "12:00").await;
    tick(&pool, &rec, t("2026-06-17T12:30:00.000Z"))
        .await
        .unwrap();
    assert_eq!(status(&pool, &row.id).await.status, "recording");
    assert_eq!(
        rec.untils.lock().unwrap().last().unwrap().1,
        "2026-06-17T14:03:00.000Z"
    );
    // Overtime: the guide moves the end to 14:40 while it records.
    game.stop_utc = at("14:40");
    resync(&pool, &[game.clone()]).await;
    let report = expand(&pool, &rec, t("2026-06-17T13:50:00.000Z"))
        .await
        .unwrap();
    assert_eq!(report.updated, 1);
    let got = status(&pool, &row.id).await;
    assert_eq!(
        (got.start_utc.clone(), got.stop_utc.clone()),
        (at("12:00"), at("14:40"))
    );
    // The running capture is told its new end; nothing is restarted.
    rec.run.lock().unwrap().insert(row.id.clone());
    tick(&pool, &rec, t("2026-06-17T14:10:00.000Z"))
        .await
        .unwrap();
    assert_eq!(
        rec.untils.lock().unwrap().last().unwrap().1,
        "2026-06-17T14:43:00.000Z"
    );
    assert_eq!(rec.started().len(), 1);
    assert!(rec.stopped().is_empty());
    // A guide that later claims it ended in the past changes nothing.
    game.stop_utc = at("13:00");
    resync(&pool, &[game]).await;
    let report = expand(&pool, &rec, t("2026-06-17T14:10:00.000Z"))
        .await
        .unwrap();
    assert_eq!(report.updated, 0);
    assert_eq!(status(&pool, &row.id).await.stop_utc, at("14:40"));
}

#[tokio::test]
async fn a_one_off_picked_from_the_guide_follows_it_too() {
    let (pool, _d, rec) = world().await;
    let mut film = GuideRow {
        title: Some("Film".into()),
        ..prog("20:00")
    };
    air(&pool, &[film.clone()]).await;
    let programme = rules::programme_at(&pool, 7, &at("20:00")).await.unwrap();
    assert_eq!(programme.as_ref().unwrap().title.as_deref(), Some("Film"));
    let one_off = NewRecording {
        title: "Film".into(),
        programme,
        ..input(7.0, &at("20:00"), &at("20:30"))
    };
    let row = schedule(&pool, &one_off, t(NOW)).await.unwrap();
    assert_eq!(row.epg_channel_id.as_deref(), Some(SHOW));
    film.stop_utc = at("21:15");
    resync(&pool, &[film]).await;
    assert_eq!(expand(&pool, &rec, t(NOW)).await.unwrap().updated, 1);
    assert_eq!(status(&pool, &row.id).await.stop_utc, at("21:15"));
    // Another programme in the slot is not this one.
    resync(&pool, &[prog("20:00")]).await;
    assert!(!expand(&pool, &rec, t(NOW)).await.unwrap().changed());
    // No guide row at that start, or no such channel: nothing to follow.
    assert!(
        rules::programme_at(&pool, 7, &at("20:01"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        rules::programme_at(&pool, 99, &at("20:00"))
            .await
            .unwrap()
            .is_none()
    );
}

// ---- retention -----------------------------------------------------------------------------

#[tokio::test]
async fn keep_last_n_prunes_the_oldest_finished_and_never_one_in_progress_or_protected() {
    let (pool, _d, mut rec) = world().await;
    let files = tempfile::tempdir().unwrap();
    rec.dir = Some(files.path().to_path_buf());
    let r = rule(&pool, json!({ "keep_last": 2 })).await;
    // Six episodes, one a day, oldest first.
    let mut ids = Vec::new();
    for day in 1..=6 {
        let start = format!("2026-06-{:02}T20:00:00.000Z", 10 + day);
        let row = NewRecording {
            title: "The Show".into(),
            rule_id: Some(r.id.clone()),
            programme: Some(GuideRow {
                start_utc: start.clone(),
                ..se("20:00", 1, day)
            }),
            ..input(
                7.0,
                &start,
                &format!("2026-06-{:02}T20:30:00.000Z", 10 + day),
            )
        };
        let row = schedule(&pool, &row, t(NOW)).await.unwrap();
        let dir = files.path().join(&row.id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("part-0001.ts"), b"x").unwrap();
        set(&pool, &row.id, "status = 'completed'").await;
        ids.push(row.id);
    }
    // The oldest is protected; the newest is still recording; one failed.
    set(&pool, &ids[0], "protected = 1").await;
    set(&pool, &ids[5], "status = 'recording'").await;
    set(&pool, &ids[1], "status = 'failed'").await;
    let report = expand(&pool, &rec, t(NOW)).await.unwrap();
    // Finished and unprotected: days 3, 4, 5. Keep the newest two.
    assert_eq!(report.pruned, 1);
    let left: HashSet<String> = list(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    let kept = |i: usize| left.contains(&ids[i]);
    assert!(kept(0), "protected");
    assert!(kept(1), "only completed recordings are pruned");
    assert!(!kept(2), "the oldest finished one goes");
    assert!(kept(3) && kept(4), "the newest two stay");
    assert!(kept(5), "in progress");
    assert!(!files.path().join(&ids[2]).exists(), "its files go with it");
    for i in [0, 3, 4, 5] {
        assert!(files.path().join(&ids[i]).join("part-0001.ts").exists());
    }
    // Stable, and the pruned episode's repeat is not recorded again.
    assert_eq!(expand(&pool, &rec, t(NOW)).await.unwrap().pruned, 0);
    air(&pool, &[se("20:00", 1, 3)]).await;
    assert_eq!(expand(&pool, &rec, t(NOW)).await.unwrap().created, 0);
    // The in-progress one finishing pushes the next oldest out.
    set(&pool, &ids[5], "status = 'completed'").await;
    assert_eq!(expand(&pool, &rec, t(NOW)).await.unwrap().pruned, 1);
    assert!(get_recording(&pool, &ids[3]).await.unwrap().is_none());
    assert!(get_recording(&pool, &ids[0]).await.unwrap().is_some());
}

// ---- review fixes ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expansions_running_at_once_schedule_each_episode_once() {
    // The scheduler and every request that changes the schedule expand; two
    // at once must not both find an episode unscheduled.
    let (pool, _d, rec) = world().await;
    air(
        &pool,
        &[se("20:00", 1, 1), se("21:00", 1, 2), se("22:00", 1, 3)],
    )
    .await;
    rule(&pool, json!({})).await;
    let mut runs = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let (pool, rec) = (pool.clone(), rec.clone());
        runs.spawn(async move { expand(&pool, &rec, t(NOW)).await.unwrap().created });
    }
    let mut created = 0;
    while let Some(n) = runs.join_next().await {
        created += n.unwrap();
    }
    assert_eq!(created, 3);
    assert_eq!(starts(&slots(&pool).await), ["20:00", "21:00", "22:00"]);
}

#[tokio::test]
async fn another_episode_in_the_same_slot_is_what_the_recording_becomes() {
    let (pool, _d, rec) = world().await;
    rule(&pool, json!({})).await;
    resync(&pool, &[se("20:00", 1, 1)]).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    let one = at_start(&pool, "20:00").await;
    assert_eq!((one.season, one.episode), (Some(1), Some(1)));
    // The guide changes its mind: episode 2 goes out in that slot.
    resync(&pool, &[se("20:00", 1, 2)]).await;
    expand(&pool, &rec, t(NOW)).await.unwrap();
    let now = status(&pool, &one.id).await;
    assert_eq!((now.season, now.episode), (Some(1), Some(2)));
    assert_eq!(
        now.program_key.as_deref(),
        Some(Episode::of(&se("20:00", 1, 2)).key().as_str())
    );
    assert_eq!(slots(&pool).await.len(), 1);
    assert!(!expand(&pool, &rec, t(NOW)).await.unwrap().changed());
    // Episode 1 was never recorded: its next showing is taken.
    resync(&pool, &[se("20:00", 1, 2), se("23:00", 1, 1)]).await;
    assert_eq!(expand(&pool, &rec, t(NOW)).await.unwrap().created, 1);
    assert_eq!(starts(&slots(&pool).await), ["20:00", "23:00"]);
    assert_eq!(at_start(&pool, "23:00").await.episode, Some(1));
}

#[tokio::test]
async fn a_fragment_is_not_the_episode_recorded_and_pushes_no_good_one_out() {
    let (pool, _d, mut rec) = world().await;
    let files = tempfile::tempdir().unwrap();
    rec.dir = Some(files.path().to_path_buf());
    let r = rule(&pool, json!({ "keep_last": 1 })).await;
    let mut ids = Vec::new();
    for day in 1..=2 {
        let start = format!("2026-06-{:02}T20:00:00.000Z", 10 + day);
        let row = NewRecording {
            title: "The Show".into(),
            rule_id: Some(r.id.clone()),
            programme: Some(GuideRow {
                start_utc: start.clone(),
                ..se("20:00", 1, day)
            }),
            ..input(
                7.0,
                &start,
                &format!("2026-06-{:02}T20:30:00.000Z", 10 + day),
            )
        };
        let row = schedule(&pool, &row, t(NOW)).await.unwrap();
        let dir = files.path().join(&row.id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("part-0001.ts"), b"x").unwrap();
        set(&pool, &row.id, "status = 'completed'").await;
        ids.push(row.id);
    }
    // Episode 2, the newer: ten seconds of its half hour.
    set(&pool, &ids[1], "partial = 1, gap_secs = 1790").await;
    let report = expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(report.pruned, 0, "the one good episode is the one kept");
    assert!(get_recording(&pool, &ids[0]).await.unwrap().is_some());
    assert!(files.path().join(&ids[0]).join("part-0001.ts").exists());
    // The fragment is not "episode 2 recorded": its repeat is taken, and
    // episode 1's is not.
    air(&pool, &[se("20:00", 1, 2), se("21:00", 1, 1)]).await;
    assert_eq!(expand(&pool, &rec, t(NOW)).await.unwrap().created, 1);
    assert_eq!(at_start(&pool, "20:00").await.episode, Some(2));
}

#[tokio::test]
async fn a_recording_moved_to_the_other_tuner_device_stays_the_same_recording() {
    let (pool, _d, mut rec) = world().await;
    let (base, span) = (crate::tuner::TUNER_ID_BASE, crate::tuner::DEVICE_SPAN);
    // Channel 5.1 on two devices, 6.1 on the first; one tuner each.
    let (five_a, six_a, five_b) = (base + 5_001, base + 6_001, base + span + 5_001);
    channel(&pool, five_a, "Five", SHOW).await;
    channel(&pool, six_a, "Six", "other.us").await;
    channel(&pool, five_b, "Five", SHOW).await;
    rec.caps = HashMap::from([(source_group(five_a), 1), (source_group(five_b), 1)]);
    rec.twins = HashMap::from([
        (five_a, vec![(five_b, "Five".to_string())]),
        (five_b, vec![(five_a, "Five".to_string())]),
    ]);
    air(&pool, &[se("20:00", 1, 1)]).await;
    // The first device's tuner goes to a film that outranks the episode.
    let film = NewRecording {
        title: "Film".into(),
        priority: 9,
        ..input(six_a as f64, &at("19:30"), &at("21:00"))
    };
    schedule(&pool, &film, t(NOW)).await.unwrap();
    rule(&pool, json!({ "channel_stream_id": five_a })).await;
    let report = expand(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!((report.created, report.moved), (1, 1));
    let ep = at_start(&pool, "20:00").await;
    assert_eq!(ep.channel_stream_id, five_b);
    // What the user then set on it.
    set(
        &pool,
        &ep.id,
        "priority = 4, pad_stop_secs = 600, protected = 1",
    )
    .await;
    // Every later pass leaves it be: same row, same device, same settings.
    for _ in 0..2 {
        assert!(!expand(&pool, &rec, t(NOW)).await.unwrap().changed());
    }
    let after = get_recording(&pool, &ep.id)
        .await
        .unwrap()
        .expect("the recording keeps its id");
    assert_eq!(after.channel_stream_id, five_b);
    assert_eq!(
        (after.priority, after.pad_stop_secs, after.protected),
        (4, 600, true)
    );
    assert_eq!(list(&pool).await.unwrap().len(), 2);
}

#[tokio::test]
async fn the_conflicts_route_is_limited_per_caller() {
    let a = series_app(&[]).await;
    let mut asked = 0;
    while a.get("/api/dvr/conflicts").await.status != StatusCode::TOO_MANY_REQUESTS {
        asked += 1;
        assert!(asked <= 200, "never refused");
    }
    assert!(asked >= 1);
}

// ---- routes --------------------------------------------------------------------------------

/// Guide times for the route tests, which run on the real clock.
fn hours_from_now(h: i64) -> String {
    let now = Utc::now().timestamp() / 3600 * 3600;
    iso(DateTime::from_timestamp(now + h * 3600, 0).unwrap())
}

fn show(start: &str, season: i64, episode: i64) -> GuideRow {
    GuideRow {
        channel_id: SHOW.into(),
        start_utc: start.into(),
        stop_utc: iso(t(start) + chrono::TimeDelta::minutes(30)),
        title: Some("The Show".into()),
        season: Some(season),
        episode: Some(episode),
        ..GuideRow::default()
    }
}

async fn series_app(extra: &[(&str, &str)]) -> App {
    // Room in the mutate bucket for a test's worth of admin calls.
    let mut pairs = vec![("ARR_MUTATE_RATE_CAPACITY", "500")];
    pairs.extend_from_slice(extra);
    let a = app_cfg("enforce", "1", &pairs).await;
    channel(&a.pool, 7, "Seven", SHOW).await;
    channel(&a.pool, 8, "Eight", "other.us").await;
    a
}

#[tokio::test]
async fn rule_routes_create_list_update_and_delete_and_only_for_an_admin() {
    let a = series_app(&[]).await;
    air(
        &a.pool,
        &[
            show(&hours_from_now(2), 1, 1),
            show(&hours_from_now(5), 1, 2),
        ],
    )
    .await;
    let body = json!({ "title": "The Show", "channel_stream_id": 7, "priority": 2 }).to_string();
    // Members read; only an admin changes anything.
    for (method, uri) in [
        (Method::POST, "/api/dvr/rules"),
        (Method::POST, "/api/dvr/rules/preview"),
        (Method::POST, "/api/dvr/rules/from-programme"),
        (Method::PATCH, "/api/dvr/rules/x"),
        (Method::DELETE, "/api/dvr/rules/x"),
        (Method::PATCH, "/api/dvr/recordings/x"),
    ] {
        let res = a
            .call(method, uri, Some(("plex:7", "user")), &[], &body)
            .await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(res.json()["reason"], "admin_only");
    }
    let res = a.admin(Method::POST, "/api/dvr/rules", "{nope").await;
    assert_eq!(res.json()["error"], "invalid_json");
    let res = a
        .admin(Method::POST, "/api/dvr/rules", r#"{"title":"x"}"#)
        .await;
    assert_eq!(
        (res.status, res.json()["error"].clone()),
        (StatusCode::BAD_REQUEST, json!("missing_channel"))
    );
    let res = a
        .admin(
            Method::POST,
            "/api/dvr/rules",
            r#"{"title":"x","channel_stream_id":999}"#,
        )
        .await;
    assert_eq!(res.json()["error"], "unknown_channel");

    // Create: the rule and what it scheduled straight away.
    let res = a.admin(Method::POST, "/api/dvr/rules", &body).await;
    assert_eq!(res.status, StatusCode::CREATED);
    let made = res.json();
    let id = made["rule"]["id"].as_str().unwrap().to_string();
    assert_eq!(made["rule"]["channel_name"], "Seven");
    assert_eq!(made["rule"]["scheduled"], 2);
    assert_eq!(made["recordings"].as_array().unwrap().len(), 2);
    assert_eq!(made["recordings"][0]["rule_id"], id.as_str());
    assert_eq!(made["recordings"][0]["priority"], 2);
    assert_eq!(made["recordings"][0]["conflict"], Value::Null);
    // The same series on the same channel again is refused with the rule.
    let res = a.admin(Method::POST, "/api/dvr/rules", &body).await;
    assert_eq!(res.status, StatusCode::CONFLICT);
    assert_eq!(res.json(), json!({ "error": "rule_exists", "rule_id": id }));

    let listed = a.get("/api/dvr/rules").await.json();
    assert_eq!(listed["rules"].as_array().unwrap().len(), 1);
    assert_eq!(listed["rules"][0]["title"], "The Show");
    assert!(listed["rules"][0].get("title_norm").is_none());
    let one = a.get(&format!("/api/dvr/rules/{id}")).await.json();
    assert_eq!(one["rule"]["new_only"], false);
    assert_eq!(
        a.get("/api/dvr/rules/nope").await.status,
        StatusCode::NOT_FOUND
    );
    let upcoming = a.get(&format!("/api/dvr/rules/{id}/upcoming")).await.json();
    let up = upcoming["recordings"].as_array().unwrap();
    assert_eq!(up.len(), 2);
    assert!(
        up[0]["start_utc"].as_str() < up[1]["start_utc"].as_str(),
        "soonest first"
    );
    assert_eq!(
        a.get("/api/dvr/rules/nope/upcoming").await.status,
        StatusCode::NOT_FOUND
    );

    // Update: padding and priority reach what is scheduled.
    let res = a
        .admin(
            Method::PATCH,
            &format!("/api/dvr/rules/{id}"),
            r#"{"pad_stop_secs":600,"priority":7,"keep_last":5}"#,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()["rule"]["keep_last"], 5);
    let up = a.get(&format!("/api/dvr/rules/{id}/upcoming")).await.json();
    assert_eq!(up["recordings"][0]["pad_stop_secs"], 600);
    assert_eq!(up["recordings"][0]["priority"], 7);
    let res = a
        .admin(
            Method::PATCH,
            &format!("/api/dvr/rules/{id}"),
            r#"{"priority":1000}"#,
        )
        .await;
    assert_eq!(res.json()["error"], "invalid_priority");
    assert_eq!(
        a.admin(Method::PATCH, "/api/dvr/rules/nope", "{}")
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // Delete: its scheduled recordings go with it.
    let res = a
        .admin(Method::DELETE, &format!("/api/dvr/rules/{id}"), "")
        .await;
    assert_eq!(res.json(), json!({ "status": "deleted", "removed": 2 }));
    assert!(list(&a.pool).await.unwrap().is_empty());
    assert_eq!(
        a.admin(Method::DELETE, &format!("/api/dvr/rules/{id}"), "")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn record_series_from_a_programme_and_preview_what_a_rule_would_take() {
    let a = series_app(&[]).await;
    let (first, repeat, second) = (hours_from_now(2), hours_from_now(4), hours_from_now(6));
    let mut pilot = show(&first, 1, 1);
    pilot.series_id = Some("01234567".into());
    pilot.is_new = true;
    let mut rerun = show(&repeat, 1, 1);
    rerun.is_repeat = true;
    air(&a.pool, &[pilot, rerun, show(&second, 1, 2)]).await;

    // Preview saves nothing.
    let body = json!({ "title": "the show", "channel_stream_id": 7 }).to_string();
    let res = a.admin(Method::POST, "/api/dvr/rules/preview", &body).await;
    assert_eq!(res.status, StatusCode::OK);
    let airings = res.json()["airings"].as_array().unwrap().clone();
    assert_eq!(
        airings.len(),
        2,
        "two episodes, the repeat folded into the first"
    );
    assert_eq!(airings[0]["start_utc"], first.as_str());
    assert_eq!(airings[0]["airings"], 2);
    assert_eq!(airings[0]["would_record"], true);
    assert_eq!(airings[0]["program_key"], "e:01234567:s1e1");
    assert_eq!(airings[1]["start_utc"], second.as_str());
    assert!(list(&a.pool).await.unwrap().is_empty());
    assert!(
        a.get("/api/dvr/rules").await.json()["rules"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let res = a
        .admin(Method::POST, "/api/dvr/rules/preview", r#"{"title":""}"#)
        .await;
    assert_eq!(res.json()["error"], "missing_title");

    // "Record series" on the guide entry.
    let body = json!({ "channel_stream_id": 7, "start_utc": first, "new_only": true }).to_string();
    let res = a
        .admin(Method::POST, "/api/dvr/rules/from-programme", &body)
        .await;
    assert_eq!(res.status, StatusCode::CREATED);
    let made = res.json();
    assert_eq!(made["rule"]["title"], "The Show");
    assert_eq!(made["rule"]["series_id"], "01234567");
    assert_eq!(made["rule"]["channel_stream_id"], 7);
    assert_eq!(made["rule"]["new_only"], true);
    assert_eq!(made["recordings"].as_array().unwrap().len(), 2);
    assert_eq!(made["recordings"][0]["sub_title"], Value::Null);
    assert_eq!(made["recordings"][0]["season"], 1);
    for (body, status, code) in [
        (
            json!({ "channel_stream_id": 7, "start_utc": hours_from_now(3) }),
            StatusCode::NOT_FOUND,
            "programme_not_found",
        ),
        (
            json!({ "channel_stream_id": 7, "start_utc": "soon" }),
            StatusCode::BAD_REQUEST,
            "invalid_time",
        ),
        (
            json!({ "start_utc": first }),
            StatusCode::BAD_REQUEST,
            "invalid_channel",
        ),
        (json!([1]), StatusCode::BAD_REQUEST, "invalid_channel"),
    ] {
        let res = a
            .admin(
                Method::POST,
                "/api/dvr/rules/from-programme",
                &body.to_string(),
            )
            .await;
        assert_eq!(
            (res.status, res.json()["error"].as_str()),
            (status, Some(code)),
            "{body}"
        );
    }
    // After it, the preview of the same rule has nothing new to add.
    let body = json!({ "title": "The Show", "channel_stream_id": 7 }).to_string();
    let res = a.admin(Method::POST, "/api/dvr/rules/preview", &body).await;
    assert!(res.json()["airings"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn conflicts_show_on_the_recording_and_the_conflicts_route_days_ahead() {
    let a = series_app(&[("IPTV_MAX_UPSTREAM_CONNECTIONS", "1")]).await;
    let post = |channel: i64, title: &str, from: i64, to: i64, priority: i64| {
        json!({
            "channel_stream_id": channel, "channel_name": "c", "title": title,
            "start_utc": hours_from_now(from), "stop_utc": hours_from_now(to),
            "priority": priority, "pad_start_secs": 60, "pad_stop_secs": 180,
        })
        .to_string()
    };
    // Three days out, one tuner, two programmes at once.
    let film = a.post(&post(7, "Film", 72, 74, 5)).await.json();
    let quiz = a.post(&post(8, "Quiz", 73, 74, 0)).await.json();
    assert_eq!(film["recording"]["conflict"], Value::Null);
    assert_eq!(
        quiz["recording"]["conflict"],
        json!({ "lost_to": film["recording"]["id"], "lost_to_title": "Film", "reason": "no_tuner" })
    );
    // The winner's window, with its padding.
    assert!(
        film["recording"]["record_start_utc"].as_str() < film["recording"]["start_utc"].as_str()
    );
    assert_eq!(film["recording"]["padding_trimmed_secs"], 0);
    // A third that fits, but only without its padding: the film's end
    // padding yields to its programme, and its start padding to the film.
    let late = a.post(&post(8, "Late", 74, 75, 0)).await.json();
    assert_eq!(late["recording"]["conflict"], Value::Null);
    assert_eq!(late["recording"]["padding_trimmed_secs"], 60);
    assert_eq!(
        late["recording"]["record_start_utc"],
        late["recording"]["start_utc"]
    );

    let res = a.get("/api/dvr/conflicts").await;
    assert_eq!(res.status, StatusCode::OK);
    let c = res.json();
    assert_eq!(c["conflicts"].as_array().unwrap().len(), 1);
    assert_eq!(c["conflicts"][0]["recording"]["title"], "Quiz");
    assert_eq!(c["conflicts"][0]["lost_to"]["title"], "Film");
    assert_eq!(c["conflicts"][0]["reason"], "no_tuner");
    // The source it is on has one tuner in all; nothing else is airing it.
    assert_eq!(c["conflicts"][0]["tuner_count"], 1);
    assert_eq!(c["conflicts"][0]["source_group"], "provider");
    assert_eq!(c["conflicts"][0]["airings"], json!([]));
    let trimmed = c["trimmed"].as_array().unwrap();
    assert_eq!(trimmed.len(), 2);
    assert_eq!(trimmed[0]["recording"]["title"], "Film");
    assert_eq!(trimmed[0]["trimmed_stop_secs"], 180);
    assert_eq!(trimmed[0]["trimmed_by"]["title"], "Late");
    // The list carries the same.
    let listed = a.get("/api/dvr/recordings").await.json();
    let lost: Vec<&Value> = listed["recordings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| !r["conflict"].is_null())
        .collect();
    assert_eq!(lost.len(), 1);
    assert_eq!(lost[0]["title"], "Quiz");
    // Raising the loser's priority swaps them.
    let id = quiz["recording"]["id"].as_str().unwrap();
    let res = a
        .admin(
            Method::PATCH,
            &format!("/api/dvr/recordings/{id}"),
            r#"{"priority":9}"#,
        )
        .await;
    assert_eq!(res.json()["recording"]["conflict"], Value::Null);
    let c = a.get("/api/dvr/conflicts").await.json();
    assert_eq!(c["conflicts"][0]["recording"]["title"], "Film");
    // Cancelling the winner clears it.
    a.admin(Method::DELETE, &format!("/api/dvr/recordings/{id}"), "")
        .await;
    let c = a.get("/api/dvr/conflicts").await.json();
    assert!(c["conflicts"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn a_recordings_padding_is_edited_and_the_dto_carries_its_coverage() {
    let a = series_app(&[]).await;
    // A one-off on a sports programme from the guide, on a provider channel:
    // no padding and no extension unless the client sends them.
    let start = hours_from_now(3);
    let mut game = show(&start, 1, 1);
    game.title = Some("The Game".into());
    game.category = Some("Sports".into());
    air(&a.pool, &[game]).await;
    let body = json!({
        "channel_stream_id": 7, "channel_name": "Seven", "title": "The Game",
        "start_utc": start, "stop_utc": hours_from_now(5),
    })
    .to_string();
    let made = a.post(&body).await.json()["recording"].clone();
    let id = made["id"].as_str().unwrap().to_string();
    assert_eq!(
        (
            made["pad_start_secs"].as_i64(),
            made["pad_stop_secs"].as_i64(),
            made["extend_secs"].as_i64()
        ),
        (Some(0), Some(0), Some(0))
    );
    assert_eq!(made["record_start_utc"], made["start_utc"]);
    assert_eq!(made["record_stop_utc"], made["stop_utc"]);
    assert_eq!(
        (made["partial"].clone(), made["protected"].clone()),
        (json!(false), json!(false))
    );
    assert_eq!(made["parts"], json!([]));
    assert_eq!(made["gaps"], json!([]));
    assert_eq!(made["captured_secs"], Value::Null);
    // Explicit padding on create; out of range is refused.
    let body = json!({
        "channel_stream_id": 8, "channel_name": "Eight", "title": "Other",
        "start_utc": hours_from_now(30), "stop_utc": hours_from_now(31),
        "pad_start_secs": 0, "pad_stop_secs": 900, "extend_secs": 10800,
    });
    let other = a.post(&body.to_string()).await.json()["recording"].clone();
    assert_eq!(other["pad_stop_secs"], 900);
    assert_eq!(other["extend_secs"], 10800);
    let mut bad_body = body.clone();
    bad_body["extend_secs"] = json!(10801);
    bad_body["start_utc"] = json!(hours_from_now(40));
    bad_body["stop_utc"] = json!(hours_from_now(41));
    assert_eq!(
        a.post(&bad_body.to_string()).await.json()["error"],
        "invalid_padding"
    );

    let patch = |body: &str| {
        let (a, uri, body) = (&a, format!("/api/dvr/recordings/{id}"), body.to_string());
        async move { a.admin(Method::PATCH, &uri, &body).await }
    };
    let res =
        patch(r#"{"pad_start_secs":300,"pad_stop_secs":0,"extend_secs":0,"protected":true}"#).await;
    assert_eq!(res.status, StatusCode::OK);
    let got = res.json()["recording"].clone();
    assert_eq!(
        (
            got["pad_start_secs"].as_i64(),
            got["pad_stop_secs"].as_i64(),
            got["extend_secs"].as_i64()
        ),
        (Some(300), Some(0), Some(0))
    );
    assert_eq!(got["protected"], true);
    assert_eq!(got["record_stop_utc"], got["stop_utc"]);
    for (body, code) in [
        (r#"{"pad_start_secs":3601}"#, "invalid_padding"),
        (r#"{"pad_stop_secs":-1}"#, "invalid_padding"),
        (r#"{"extend_secs":"lots"}"#, "invalid_padding"),
        (r#"{"priority":-101}"#, "invalid_priority"),
        (r#"{"protected":"yes"}"#, "invalid_protected"),
        ("nope", "invalid_json"),
    ] {
        let res = patch(body).await;
        assert_eq!(
            (res.status, res.json()["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some(code)),
            "{body}"
        );
    }
    assert_eq!(
        a.admin(Method::PATCH, "/api/dvr/recordings/nope", "{}")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // Finished: protection can still change, timing cannot.
    let cov = journal::Coverage {
        parts: vec![journal::Interval {
            part: 1,
            start: 1_000,
            stop: 61_000,
            bytes: 10,
        }],
        gaps: vec![journal::Gap {
            start: 61_000,
            stop: 71_500,
            reason: "stall: no data for 6s".into(),
        }],
        captured_secs: 60.0,
        gap_secs: 10.5,
        bytes: 10,
    };
    sqlx::query(
        "UPDATE dvr_recordings SET status = 'completed', partial = 1, captured_secs = 60,
            gap_secs = 10.5, bytes = 10, coverage_json = ? WHERE id = ?",
    )
    .bind(serde_json::to_string(&cov).unwrap())
    .bind(&id)
    .execute(&a.pool)
    .await
    .unwrap();
    let res = patch(r#"{"pad_stop_secs":60}"#).await;
    assert_eq!(
        (res.status, res.json()["error"].clone()),
        (StatusCode::CONFLICT, json!("already_finished"))
    );
    assert_eq!(
        patch(r#"{"protected":false}"#).await.json()["recording"]["protected"],
        false
    );
    let got = a.get(&format!("/api/dvr/recordings/{id}")).await.json()["recording"].clone();
    assert_eq!(
        (got["captured_secs"].clone(), got["gap_secs"].clone()),
        (json!(60.0), json!(10.5))
    );
    assert_eq!(
        (got["partial"].clone(), got["bytes"].clone()),
        (json!(true), json!(10))
    );
    assert_eq!(
        got["parts"],
        json!([{ "part": 1, "start_utc": "1970-01-01T00:00:01.000Z",
                 "stop_utc": "1970-01-01T00:01:01.000Z", "bytes": 10 }])
    );
    assert_eq!(
        got["gaps"],
        json!([{ "start_utc": "1970-01-01T00:01:01.000Z", "stop_utc": "1970-01-01T00:01:11.500Z",
                 "secs": 10.5, "reason": "stall: no data for 6s" }])
    );
    // Internal columns stay internal.
    for hidden in [
        "coverage_json",
        "epg_channel_id",
        "series_key",
        "program_id",
    ] {
        assert!(got.get(hidden).is_none(), "{hidden}");
    }
}

#[tokio::test]
async fn cancelling_a_rules_episode_keeps_it_cancelled_until_the_row_is_deleted() {
    let a = series_app(&[]).await;
    air(&a.pool, &[show(&hours_from_now(2), 1, 1)]).await;
    let body = json!({ "title": "The Show", "channel_stream_id": 7 }).to_string();
    let made = a.admin(Method::POST, "/api/dvr/rules", &body).await.json();
    let id = made["recordings"][0]["id"].as_str().unwrap().to_string();
    let uri = format!("/api/dvr/recordings/{id}");
    assert_eq!(
        a.admin(Method::DELETE, &uri, "").await.json()["status"],
        "cancelled"
    );
    // The expander ran in that request and did not put it back.
    let rows = list(&a.pool).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "cancelled");
    // Deleting the cancelled row forgets the decision.
    assert_eq!(
        a.admin(Method::DELETE, &uri, "").await.json()["status"],
        "deleted"
    );
    let rows = list(&a.pool).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "scheduled");
    assert_ne!(rows[0].id, id);
}

#[tokio::test]
async fn a_conflict_lists_the_episodes_other_airings() {
    let a = series_app(&[("IPTV_MAX_UPSTREAM_CONNECTIONS", "1")]).await;
    channel(&a.pool, 9, "Seven SD", SHOW).await;
    let (first, repeat, other) = (hours_from_now(48), hours_from_now(52), hours_from_now(56));
    let mut rerun = show(&repeat, 1, 1);
    rerun.is_repeat = true;
    air(&a.pool, &[show(&first, 1, 1), rerun, show(&other, 1, 2)]).await;
    // A one-off of the episode's first showing, and a film that outranks it.
    let one_off = |channel: i64, title: &str, start: &str, priority: i64| {
        json!({
            "channel_stream_id": channel, "channel_name": "c", "title": title,
            "start_utc": start, "stop_utc": iso(t(start) + chrono::TimeDelta::minutes(30)),
            "priority": priority,
        })
        .to_string()
    };
    a.post(&one_off(8, "Film", &first, 9)).await;
    let lost = a.post(&one_off(7, "The Show", &first, 0)).await.json();
    assert_eq!(lost["recording"]["season"], 1, "picked up from the guide");
    assert!(!lost["recording"]["conflict"].is_null());
    let c = a.get("/api/dvr/conflicts").await.json();
    let airings = c["conflicts"][0]["airings"].as_array().unwrap().clone();
    // The repeat of the same episode, on each channel carrying it, soonest
    // first; not episode 2, and not the showing it is already on.
    assert_eq!(airings.len(), 3, "{airings:?}");
    assert_eq!(airings[0]["start_utc"], first.as_str());
    assert_eq!(
        airings[0]["channel_stream_id"], 9,
        "the same showing on the other feed"
    );
    assert_eq!(airings[1]["start_utc"], repeat.as_str());
    assert_eq!(airings[1]["is_repeat"], true);
    assert_eq!(
        (
            airings[1]["season"].as_i64(),
            airings[1]["episode"].as_i64()
        ),
        (Some(1), Some(1))
    );
    assert_eq!(airings[2]["start_utc"], repeat.as_str());
    assert!(airings.iter().all(|x| x["start_utc"] != other.as_str()));
}

#[tokio::test]
async fn preview_from_a_guide_entry_matches_as_the_saved_rule_will_and_has_its_own_budget() {
    // Two changes a minute; previews are not counted against them.
    let a = app_cfg(
        "enforce",
        "1",
        &[
            ("ARR_MUTATE_RATE_CAPACITY", "2"),
            ("ARR_MUTATE_RATE_REFILL", "2"),
        ],
    )
    .await;
    channel(&a.pool, 7, "Seven", SHOW).await;
    let (first, second, third) = (hours_from_now(2), hours_from_now(4), hours_from_now(6));
    let series = |start: &str, ep: i64, title: &str, id: &str| GuideRow {
        title: Some(title.into()),
        series_id: Some(id.into()),
        ..show(start, 1, ep)
    };
    air(
        &a.pool,
        &[
            series(&first, 1, "The Show", "01234567"),
            // The feed retitles it; the series id still says it is the show.
            series(&second, 2, "The Show: Live", "01234567"),
            // Another series with the same title.
            series(&third, 1, "The Show", "07654321"),
        ],
    )
    .await;
    let preview = |body: Value| {
        let (a, body) = (&a, body.to_string());
        async move { a.admin(Method::POST, "/api/dvr/rules/preview", &body).await }
    };
    // By title alone: the same-titled other series too, not the retitled one.
    let by_title = preview(json!({ "title": "The Show", "channel_stream_id": 7 }))
        .await
        .json();
    let starts = |v: &Value| -> Vec<String> {
        v["airings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["start_utc"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(starts(&by_title), [first.clone(), third.clone()]);
    // From the guide entry: by its series id, as "record series" saves it.
    let from = json!({ "channel_stream_id": 7, "start_utc": first });
    let by_series = preview(from.clone()).await;
    assert_eq!(by_series.status, StatusCode::OK);
    assert_eq!(starts(&by_series.json()), [first.clone(), second.clone()]);
    assert!(
        by_series.json()["airings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x["scheduled"] == false)
    );
    for (body, status, code) in [
        (
            json!({ "channel_stream_id": 7, "start_utc": hours_from_now(3) }),
            StatusCode::NOT_FOUND,
            "programme_not_found",
        ),
        (
            json!({ "channel_stream_id": 7, "start_utc": "soon" }),
            StatusCode::BAD_REQUEST,
            "invalid_time",
        ),
        (
            json!({ "start_utc": first }),
            StatusCode::BAD_REQUEST,
            "invalid_channel",
        ),
        (json!({ "id": "nope" }), StatusCode::NOT_FOUND, "not_found"),
    ] {
        let r = preview(body.clone()).await;
        assert_eq!(
            (r.status, r.json()["error"].as_str()),
            (status, Some(code)),
            "{body}"
        );
    }
    // Many previews in, a change still goes through: separate budgets.
    for _ in 0..10 {
        assert_eq!(preview(from.clone()).await.status, StatusCode::OK);
    }
    let made = a
        .admin(
            Method::POST,
            "/api/dvr/rules/from-programme",
            &from.to_string(),
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED);
    let made = made.json();
    let id = made["rule"]["id"].as_str().unwrap();
    assert_eq!(
        starts(&json!({ "airings": made["recordings"] })),
        [first.clone(), second.clone()]
    );
    // The saved rule's preview: what it has scheduled, marked, and what a
    // change would add (here: nothing new).
    let saved = preview(json!({ "id": id })).await.json();
    let list = saved["airings"].as_array().unwrap();
    assert_eq!(starts(&saved), [first.clone(), second.clone()]);
    assert!(
        list.iter()
            .all(|x| x["scheduled"] == true && x["status"] == "scheduled")
    );
    assert_eq!(list[0]["recording_id"], made["recordings"][0]["id"]);
    assert_eq!(list[0]["would_record"], true);
    // Previews are limited too, on their own count.
    let mut limited = false;
    for _ in 0..80 {
        if preview(json!({ "id": id })).await.status == StatusCode::TOO_MANY_REQUESTS {
            limited = true;
            break;
        }
    }
    assert!(limited);
    // Only an admin previews.
    let r = a
        .call(
            Method::POST,
            "/api/dvr/rules/preview",
            Some(("plex:7", "user")),
            &[],
            "{}",
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_programme_already_on_air_is_recorded_from_now_and_marked_partial() {
    // The API takes it: started twenty minutes ago, forty to go.
    let a = series_app(&[]).await;
    let now = Utc::now();
    let body = json!({
        "channel_stream_id": 7, "channel_name": "Seven", "title": "On Now",
        "start_utc": iso(now - chrono::TimeDelta::minutes(20)),
        "stop_utc": iso(now + chrono::TimeDelta::minutes(40)),
    })
    .to_string();
    let res = a.post(&body).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.body);
    assert_eq!(res.json()["recording"]["status"], "scheduled");
    // One that has ended is still refused.
    let over = json!({
        "channel_stream_id": 7, "channel_name": "Seven", "title": "Over",
        "start_utc": iso(now - chrono::TimeDelta::minutes(60)),
        "stop_utc": iso(now - chrono::TimeDelta::minutes(1)),
    })
    .to_string();
    assert_eq!(a.post(&over).await.json()["error"], "already_ended");

    // Recorded from now on, and honest about the start it missed: the
    // programme is 11:00-13:00, the clock says 12:00.
    let hands = Hands::at(NOW);
    let r = rig_clock(TICKER, hands.clock(), &[]).await;
    let row = sched(&r.pool, ANTENNA, S11, S13).await;
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    let dir = r.stub.rec_dir();
    wait_for(|| records(&captured(&dir, &row.id)).len() >= 3).await;
    hands.set(AFTER_WINDOW);
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "completed");
    assert!(got.partial);
    let cov: journal::Coverage =
        serde_json::from_str(got.coverage_json.as_deref().unwrap()).unwrap();
    let first = &cov.gaps[0];
    assert_eq!(first.reason, "not_started");
    assert_eq!(first.start, t(S11).timestamp_millis());
    // An hour was gone before it began (less what the first write is
    // credited with).
    assert!(first.stop - first.start >= 3_590_000, "{first:?}");
}
