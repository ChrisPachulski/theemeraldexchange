use super::*;
use proptest::prelude::*;

const MIN: Ms = 60_000;

fn air(channel: i64, start_min: Ms, stop_min: Ms) -> Airing {
    Airing {
        channel,
        group: "g".into(),
        start: start_min * MIN,
        stop: stop_min * MIN,
    }
}

fn item(id: &str, priority: i64, airings: Vec<Airing>) -> Item {
    Item {
        id: id.into(),
        priority,
        active: false,
        pad_start: 0,
        pad_stop: 0,
        airings,
    }
}

fn padded(id: &str, priority: i64, airings: Vec<Airing>) -> Item {
    Item {
        pad_start: MIN,
        pad_stop: 3 * MIN,
        ..item(id, priority, airings)
    }
}

fn cap(n: usize) -> impl Capacity {
    move |_: &str| n
}

fn rec<'a>(out: &'a BTreeMap<String, Outcome>, id: &str) -> &'a Placed {
    out[id]
        .placed()
        .unwrap_or_else(|| panic!("{id} lost: {:?}", out[id]))
}

fn lost_to(out: &BTreeMap<String, Outcome>, id: &str) -> Option<String> {
    match &out[id] {
        Outcome::Lose { lost_to, reason } => {
            assert_eq!(*reason, NO_TUNER);
            lost_to.clone()
        }
        other => panic!("{id} recorded: {other:?}"),
    }
}

#[test]
fn everything_records_when_tuners_suffice_with_full_padding() {
    let items = [
        padded("a", 0, vec![air(1, 0, 60)]),
        padded("b", 0, vec![air(2, 30, 90)]),
    ];
    let out = assign(&items, &cap(2));
    let a = rec(&out, "a");
    assert_eq!((a.start, a.stop), (-MIN, 63 * MIN));
    assert_eq!(
        (a.trimmed_start, a.trimmed_stop, &a.trimmed_by),
        (0, 0, &None)
    );
    let b = rec(&out, "b");
    assert_eq!((b.airing, b.start, b.stop), (0, 29 * MIN, 93 * MIN));
}

#[test]
fn the_higher_priority_wins_the_only_tuner_and_the_loser_says_who() {
    let items = [
        item("low", 1, vec![air(1, 0, 60)]),
        item("high", 5, vec![air(2, 30, 90)]),
    ];
    let out = assign(&items, &cap(1));
    assert_eq!(rec(&out, "high").airing, 0);
    assert_eq!(lost_to(&out, "low").as_deref(), Some("high"));
    // No tuner at all: nobody to blame.
    let out = assign(&items, &cap(0));
    assert_eq!(lost_to(&out, "high"), None);
    assert_eq!(lost_to(&out, "low"), None);
}

#[test]
fn a_conflicted_recording_moves_to_its_repeat() {
    let items = [
        item("high", 5, vec![air(2, 0, 60)]),
        item("low", 1, vec![air(1, 0, 60), air(1, 180, 240)]),
    ];
    let out = assign(&items, &cap(1));
    assert_eq!(rec(&out, "high").airing, 0);
    let low = rec(&out, "low");
    assert_eq!((low.airing, low.start, low.stop), (1, 180 * MIN, 240 * MIN));
    // With a second tuner it keeps the earliest airing.
    assert_eq!(rec(&assign(&items, &cap(2)), "low").airing, 0);
}

#[test]
fn the_earliest_airing_is_preferred_whatever_order_they_are_listed_in() {
    // Scheduled on the late airing (index 0), an earlier one is free: move.
    let items = [item("a", 0, vec![air(1, 180, 240), air(1, 0, 60)])];
    assert_eq!(rec(&assign(&items, &cap(1)), "a").airing, 1);
}

#[test]
fn at_equal_priority_the_one_with_no_repeat_takes_tonights_slot() {
    let items = [
        // "a" sorts first by id and by stop, but it has a repeat.
        item("a", 0, vec![air(1, 0, 60), air(1, 300, 360)]),
        item("b", 0, vec![air(2, 0, 61)]),
    ];
    let out = assign(&items, &cap(1));
    assert_eq!(rec(&out, "b").airing, 0);
    assert_eq!(rec(&out, "a").airing, 1);
}

#[test]
fn an_in_progress_recording_keeps_its_tuner_at_equal_priority_only() {
    let mut running = item("running", 0, vec![air(1, 0, 120), air(1, 300, 420)]);
    running.active = true;
    let items = [running.clone(), item("new", 0, vec![air(2, 30, 60)])];
    let out = assign(&items, &cap(1));
    // Never moved to its repeat mid-recording.
    assert_eq!(rec(&out, "running").airing, 0);
    assert_eq!(lost_to(&out, "new").as_deref(), Some("running"));
    // A higher priority takes the tuner from it.
    let items = [running, item("new", 9, vec![air(2, 30, 60)])];
    let out = assign(&items, &cap(1));
    assert_eq!(rec(&out, "new").airing, 0);
    assert_eq!(lost_to(&out, "running").as_deref(), Some("new"));
}

#[test]
fn back_to_back_on_one_channel_needs_one_tuner() {
    let items = [
        padded("first", 0, vec![air(7, 0, 60)]),
        padded("second", 0, vec![air(7, 60, 120)]),
    ];
    let out = assign(&items, &cap(1));
    let (a, b) = (rec(&out, "first"), rec(&out, "second"));
    // Padding is trimmed at the boundary; neither hard window is touched.
    assert_eq!((a.start, a.stop), (-MIN, 60 * MIN));
    assert_eq!(
        (a.trimmed_stop, a.trimmed_by.as_deref()),
        (3 * MIN, Some("second"))
    );
    assert_eq!((b.start, b.stop), (60 * MIN, 123 * MIN));
    assert_eq!(
        (b.trimmed_start, b.trimmed_by.as_deref()),
        (MIN, Some("first"))
    );
    // With a spare tuner both keep their padding.
    let out = assign(&items, &cap(2));
    assert_eq!(rec(&out, "first").stop, 63 * MIN);
    assert_eq!(rec(&out, "second").start, 59 * MIN);
}

#[test]
fn padding_yields_to_programme_time_but_programme_time_never_yields() {
    let items = [
        // High priority with long soft time (a live-event extension).
        Item {
            pad_stop: 60 * MIN,
            ..padded("game", 9, vec![air(1, 0, 120)])
        },
        // Low priority programme inside the game's extension.
        padded("show", 1, vec![air(2, 150, 180)]),
    ];
    let out = assign(&items, &cap(1));
    let (game, show) = (rec(&out, "game"), rec(&out, "show"));
    // The extension is cut where the show's programme starts...
    assert_eq!(game.stop, 150 * MIN);
    assert_eq!(
        (game.trimmed_stop, game.trimmed_by.as_deref()),
        (30 * MIN, Some("show"))
    );
    // ...and the show's own pre-roll yields to the extension granted before it.
    assert_eq!((show.start, show.stop), (150 * MIN, 183 * MIN));
    assert_eq!(show.trimmed_by.as_deref(), Some("game"));
}

#[test]
fn partial_padding_is_granted_up_to_the_next_programme() {
    let items = [
        padded("a", 0, vec![air(1, 0, 60)]),
        padded("b", 0, vec![air(2, 62, 90)]),
    ];
    let out = assign(&items, &cap(1));
    // Two of a's three end minutes fit before b's programme starts.
    assert_eq!(rec(&out, "a").stop, 62 * MIN);
    assert_eq!(rec(&out, "a").trimmed_stop, MIN);
    assert_eq!(rec(&out, "b").start, 62 * MIN);
}

#[test]
fn groups_have_their_own_tuners() {
    let other = |c, a, b| Airing {
        group: "h".into(),
        ..air(c, a, b)
    };
    let items = [
        item("a", 0, vec![air(1, 0, 60)]),
        item("b", 0, vec![other(2, 0, 60)]),
        item("c", 0, vec![air(3, 0, 60), other(3, 0, 60)]),
    ];
    let caps = |g: &str| if g == "g" { 1 } else { 2 };
    let out = assign(&items, &caps);
    assert_eq!(rec(&out, "a").airing, 0);
    assert_eq!(rec(&out, "b").airing, 0);
    // The same showing on the other device.
    assert_eq!(rec(&out, "c").airing, 1);
}

#[test]
fn half_open_windows_touching_is_not_overlap() {
    let items = [
        item("a", 0, vec![air(1, 0, 60)]),
        item("b", 0, vec![air(2, 60, 120)]),
    ];
    let out = assign(&items, &cap(1));
    assert!(out.values().all(|o| o.placed().is_some()));
}

/// Why "adding a tuner never loses a recording" cannot hold recording by
/// recording when priorities are respected: with one tuner X and Y are both
/// blocked (by H1 and H2) and the low-priority `i` fits in the gap; with two,
/// X and Y both record and together fill the gap `i` used. Keeping `i` would
/// mean dropping X or Y, which outrank it. What does hold is checked by
/// `more_tuners_never_make_the_schedule_worse` below.
#[test]
fn a_second_tuner_can_displace_a_lower_priority_recording() {
    let items = [
        item("h1", 9, vec![air(1, 0, 10)]),
        item("h2", 9, vec![air(2, 20, 30)]),
        item("x", 5, vec![air(3, 5, 15)]),
        item("y", 5, vec![air(4, 12, 25)]),
        item("i", 1, vec![air(5, 12, 15)]),
    ];
    let one = assign(&items, &cap(1));
    assert!(one["i"].placed().is_some());
    assert_eq!(lost_to(&one, "x").as_deref(), Some("h1"));
    let two = assign(&items, &cap(2));
    assert!(two["x"].placed().is_some() && two["y"].placed().is_some());
    assert_eq!(lost_to(&two, "i").as_deref(), Some("x"));
}

// ---- properties ----------------------------------------------------------------------

fn arb_airing() -> impl Strategy<Value = Airing> {
    (0i64..6, 0usize..2, 0i64..40, 1i64..12).prop_map(|(channel, g, start, len)| Airing {
        channel,
        group: ["g", "h"][g].into(),
        start: start * 10 * MIN,
        stop: (start + len) * 10 * MIN,
    })
}

fn arb_items(max: usize) -> impl Strategy<Value = Vec<Item>> {
    prop::collection::vec(
        (
            0i64..4,
            any::<bool>(),
            0i64..4,
            0i64..8,
            prop::collection::vec(arb_airing(), 1..4),
        ),
        0..max,
    )
    .prop_map(|v| {
        v.into_iter()
            .enumerate()
            .map(
                |(n, (priority, active, pad_start, pad_stop, airings))| Item {
                    id: format!("r{n:02}"),
                    priority,
                    active,
                    pad_start: pad_start * 5 * MIN,
                    pad_stop: pad_stop * 15 * MIN,
                    airings,
                },
            )
            .collect()
    })
}

/// Peak concurrent windows per group, by brute force over every boundary.
fn peak(windows: &[(String, Ms, Ms)], group: &str) -> usize {
    let mine: Vec<&(String, Ms, Ms)> = windows.iter().filter(|w| w.0 == group).collect();
    mine.iter()
        .map(|w| mine.iter().filter(|o| o.1 <= w.1 && w.1 < o.2).count())
        .max()
        .unwrap_or(0)
}

fn captured(items: &[Item], out: &BTreeMap<String, Outcome>) -> Vec<(String, Ms, Ms)> {
    items
        .iter()
        .filter_map(|i| {
            let p = out[&i.id].placed()?;
            Some((i.airings[p.airing].group.clone(), p.start, p.stop))
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn no_instant_exceeds_capacity(items in arb_items(14), g in 0usize..4, h in 0usize..4) {
        let caps = move |group: &str| if group == "g" { g } else { h };
        let out = assign(&items, &caps);
        prop_assert_eq!(out.len(), items.len());
        let windows = captured(&items, &out);
        prop_assert!(peak(&windows, "g") <= g, "g over {g}: {windows:?}");
        prop_assert!(peak(&windows, "h") <= h, "h over {h}: {windows:?}");
    }

    #[test]
    fn programme_time_is_never_trimmed_and_padding_never_exceeds_the_request(
        items in arb_items(14), n in 1usize..4,
    ) {
        let out = assign(&items, &cap(n));
        for i in &items {
            let Some(p) = out[&i.id].placed() else { continue };
            let a = &i.airings[p.airing];
            prop_assert!(p.start <= a.start && a.stop <= p.stop);
            prop_assert_eq!(a.start - p.start + p.trimmed_start, i.pad_start);
            prop_assert_eq!(p.stop - a.stop + p.trimmed_stop, i.pad_stop);
            prop_assert_eq!(p.trimmed_start + p.trimmed_stop > 0, p.trimmed_by.is_some());
            if i.active {
                prop_assert_eq!(p.airing, 0);
            }
        }
    }

    #[test]
    fn the_result_does_not_depend_on_input_order(
        items in arb_items(12), n in 0usize..4, seed in any::<u64>(),
    ) {
        let want = assign(&items, &cap(n));
        let mut shuffled = items.clone();
        // Fisher-Yates on a seeded LCG.
        let mut s = seed;
        for i in (1..shuffled.len()).rev() {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            shuffled.swap(i, (s >> 33) as usize % (i + 1));
        }
        prop_assert_eq!(assign(&shuffled, &cap(n)), want);
    }

    /// A lost recording really had no tuner: at each of its airings the
    /// recordings ranked above it (alone) already fill the group.
    #[test]
    fn nothing_is_dropped_for_a_lower_ranked_recording(items in arb_items(12), n in 0usize..4) {
        let out = assign(&items, &cap(n));
        let order = rank(&items);
        for (pos, &i) in order.iter().enumerate() {
            if out[&items[i].id].placed().is_some() {
                continue;
            }
            let above: Vec<(String, Ms, Ms)> = order[..pos]
                .iter()
                .filter_map(|&o| {
                    let p = out[&items[o].id].placed()?;
                    let a = &items[o].airings[p.airing];
                    Some((a.group.clone(), a.start, a.stop))
                })
                .collect();
            let tries = if items[i].active { 1 } else { items[i].airings.len() };
            for a in &items[i].airings[..tries] {
                let mut with = above.clone();
                with.push((a.group.clone(), a.start, a.stop));
                prop_assert!(peak(&with, &a.group) > n, "{} fits at {a:?}", items[i].id);
            }
        }
    }

    /// Adding a tuner never makes the schedule worse: going down the ranking,
    /// the first recording whose fate changes is one that now records (or
    /// records an earlier showing). A lower-ranked recording can only lose its
    /// place to recordings that outrank it and newly fit (see
    /// `a_second_tuner_can_displace_a_lower_priority_recording`).
    #[test]
    fn more_tuners_never_make_the_schedule_worse(items in arb_items(12), n in 0usize..4) {
        let (few, more) = (assign(&items, &cap(n)), assign(&items, &cap(n + 1)));
        for &i in &rank(&items) {
            let item = &items[i];
            let start = |o: &Outcome| o.placed().map(|p| item.airings[p.airing].start);
            match (start(&few[&item.id]), start(&more[&item.id])) {
                (a, b) if a == b => continue,
                (None, Some(_)) => break,
                (Some(a), Some(b)) if b < a => break,
                (a, b) => prop_assert!(false, "{} went from {a:?} to {b:?}", item.id),
            }
        }
    }

    /// With one priority and one showing each (so nothing can outrank or
    /// move), adding a tuner never loses a recording that was being made, and
    /// never records fewer.
    #[test]
    fn at_one_priority_more_tuners_never_record_fewer(
        airings in prop::collection::vec(arb_airing(), 0..14), n in 0usize..4,
    ) {
        let items: Vec<Item> = airings
            .into_iter()
            .enumerate()
            .map(|(k, a)| item(&format!("r{k:02}"), 0, vec![Airing { group: "g".into(), ..a }]))
            .collect();
        let count = |n| assign(&items, &cap(n)).values().filter(|o| o.placed().is_some()).count();
        prop_assert!(count(n + 1) >= count(n));
        prop_assert_eq!(count(usize::MAX), items.len());
    }

    /// Which of its airings an item currently sits on does not change the
    /// plan, so applying the planner's moves and planning again is a no-op.
    #[test]
    fn applying_the_moves_and_planning_again_changes_nothing(
        items in arb_items(12), n in 0usize..4,
    ) {
        let first = assign(&items, &cap(n));
        let moved: Vec<Item> = items
            .iter()
            .map(|i| {
                let mut i = i.clone();
                if let Some(p) = first[&i.id].placed() {
                    i.airings.swap(0, p.airing);
                }
                i
            })
            .collect();
        let again = assign(&moved, &cap(n));
        for i in &moved {
            match (&first[&i.id], &again[&i.id]) {
                (Outcome::Record(a), Outcome::Record(b)) => {
                    prop_assert_eq!(b.airing, 0, "{} moves again", &i.id);
                    prop_assert_eq!((a.start, a.stop), (b.start, b.stop));
                }
                (Outcome::Lose { .. }, Outcome::Lose { .. }) => {}
                (a, b) => prop_assert!(false, "{}: {a:?} then {b:?}", i.id),
            }
        }
    }

    /// Unlimited tuners: everything records on its earliest showing, untrimmed.
    #[test]
    fn with_enough_tuners_nothing_is_lost_moved_late_or_trimmed(items in arb_items(12)) {
        let out = assign(&items, &cap(usize::MAX));
        for i in &items {
            let p = out[&i.id].placed().unwrap();
            prop_assert_eq!((p.trimmed_start, p.trimmed_stop), (0, 0));
            if !i.active {
                let earliest = i.airings.iter().map(|a| a.start).min().unwrap();
                prop_assert_eq!(i.airings[p.airing].start, earliest);
            }
        }
    }
}
