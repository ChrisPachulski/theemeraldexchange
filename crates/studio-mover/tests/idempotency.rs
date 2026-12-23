//! The apply contract: stable ids, second passes update instead of
//! duplicating, and the self-check's scorer is not vacuous.

use studio_mover::apply::{MemoryTarget, apply, plan_ops};
use studio_mover::check::{GenConfig, generate, score};
use studio_mover::csv::{CsvReader, write_field};
use studio_mover::people::customers_header_score;
use studio_mover::{ImportPlan, MemBundle, MoveReport, Options, run_move};

fn mv(b: &MemBundle, o: &Options) -> (ImportPlan, MoveReport) {
    run_move(b, o).expect("in-memory bundle")
}

fn clean(seed: u64, members: usize) -> (MemBundle, Options) {
    let g = generate(&GenConfig {
        seed,
        members,
        corrupt: false,
    });
    (g.bundle, g.options)
}

/// Re-render a customers file in another dialect: columns reversed,
/// semicolons, CRLF, a byte-order mark, every field quoted, emails upper-cased.
fn other_dialect(bytes: &[u8]) -> Vec<u8> {
    let mut rd = CsvReader::new(bytes, &customers_header_score).expect("read");
    let mut out = String::from("\u{feff}");
    let mut email_col = None;
    let mut first = true;
    while let Some(rec) = rd.next_record().expect("read") {
        if first {
            email_col = rec.fields.iter().position(|f| f == "email");
            rd.set_expected(rec.fields.len());
        }
        let mut fields = rec.fields.clone();
        if !first && let Some(i) = email_col {
            fields[i] = format!(" {} ", fields[i].to_uppercase());
        }
        fields.reverse();
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                out.push(';');
            }
            write_field(&mut out, f, ';', true);
        }
        out.push_str("\r\n");
        first = false;
    }
    out.into_bytes()
}

#[test]
fn same_bundle_twice_gives_the_same_bytes() {
    let g = generate(&GenConfig {
        seed: 42,
        members: 300,
        corrupt: true,
    });
    let (p1, r1) = mv(&g.bundle, &g.options);
    let (p2, r2) = mv(&g.bundle, &g.options);
    assert_eq!(
        serde_json::to_vec(&p1).expect("json"),
        serde_json::to_vec(&p2).expect("json")
    );
    assert_eq!(
        serde_json::to_vec(&r1).expect("json"),
        serde_json::to_vec(&r2).expect("json")
    );
}

#[test]
fn the_same_customer_in_another_dialect_gives_the_same_plan() {
    let (b, o) = clean(7, 200);
    let (p1, _) = mv(&b, &o);
    let mut b2 = b.clone();
    let csv = b2.0.get_mut("customers.csv").expect("customers file");
    *csv = other_dialect(csv);
    let (p2, r2) = mv(&b2, &o);
    assert!(r2.reconciliation.all_balanced);
    assert_eq!(
        p1, p2,
        "ids and content must not depend on how the file is written"
    );
    assert!(!p1.members.is_empty() && !p1.subscriptions.is_empty());
}

#[test]
fn ids_depend_on_the_tenant() {
    let (b, o) = clean(7, 20);
    let (p1, _) = mv(&b, &o);
    let (p2, _) = mv(
        &b,
        &Options {
            tenant: "another-tenant".into(),
            ..o
        },
    );
    assert_ne!(p1.members[0].id, p2.members[0].id);
    assert_ne!(p1.videos[0].id, p2.videos[0].id);
}

#[test]
fn a_second_pass_updates_instead_of_duplicating() {
    let (b, o) = clean(11, 120);
    let (first, _) = mv(&b, &o);
    // A newer export of the same customer: one renewal date moved on by a
    // month, one new member, in a different dialect.
    let text = String::from_utf8(b.0["customers.csv"].clone()).expect("utf-8");
    let old_date = first
        .subscriptions
        .iter()
        .find_map(|s| s.next_renewal_at.clone())
        .expect("an active subscription");
    assert_eq!(
        text.matches(&old_date).count(),
        1,
        "date is unique in the file"
    );
    let mut newer = text.replace(&old_date, "2028-01-01T00:00:00Z");
    let template = text.lines().nth(1).expect("a data row");
    let old_email = template.split(',').nth(1).expect("email column");
    let old_id = template.split(',').next().expect("id column");
    newer.push_str(
        &template
            .replace(old_email, "brand.new@example.com")
            .replacen(old_id, "999999999999", 1),
    );
    newer.push('\n');
    let mut b2 = b.clone();
    b2.0.insert("customers.csv".into(), other_dialect(newer.as_bytes()));
    let (second, rep2) = mv(&b2, &o);
    assert!(rep2.reconciliation.all_balanced);
    assert_eq!(second.members.len(), first.members.len() + 1);

    let ops1 = plan_ops(None, &first);
    let mut target = MemoryTarget::default();
    apply(&mut target, &ops1);
    let after_first = target.clone();
    assert_eq!(target.writes as usize, ops1.ops.len());
    // Applying the same plan again writes nothing.
    apply(&mut target, &plan_ops(Some(&first), &first));
    assert_eq!(target, after_first);

    let ops2 = plan_ops(Some(&first), &second);
    let count = |c: &str| ops2.summary.get(c).copied().unwrap_or(0);
    assert_eq!(
        count("update"),
        1,
        "exactly the subscription whose date moved"
    );
    assert!(count("create") >= 2, "the new member and what they hold");
    assert_eq!(count("absent"), 0);
    let updated = ops2
        .ops
        .iter()
        .find(|op| op.change == "update")
        .expect("one update");
    assert_eq!(updated.kind, "subscription");
    let before = target.writes;
    apply(&mut target, &ops2);
    assert_eq!(target.writes - before, count("update") + count("create"));
    // One entry per entity: nothing was duplicated.
    assert_eq!(target.held.len(), ops2.ops.len());
    apply(&mut target, &ops2);
    assert_eq!(target.writes - before, count("update") + count("create"));
}

#[test]
fn the_scorer_notices_a_wrong_plan() {
    let g = generate(&GenConfig {
        seed: 5,
        members: 80,
        corrupt: false,
    });
    let (plan, rep) = mv(&g.bundle, &g.options);
    assert_eq!(score(&g.truth, &plan, &rep).failures(), 0);

    // A renewal one hour off.
    let mut bad = plan.clone();
    let s = bad
        .subscriptions
        .iter_mut()
        .find(|s| s.next_renewal_at.is_some())
        .expect("active subscription");
    let t =
        studio_mover::dates::parse_utc(s.next_renewal_at.as_deref().expect("date")).expect("utc");
    s.next_renewal_at = Some(studio_mover::dates::fmt_utc(t + 3600));
    assert!(score(&g.truth, &bad, &rep).renewals.wrong >= 1);

    // A member silently dropped.
    let mut bad = plan.clone();
    bad.members.pop();
    assert!(score(&g.truth, &bad, &rep).members.wrong >= 1);

    // A video with another title, and a collection out of order.
    let mut bad = plan.clone();
    bad.videos[0].title = Some("Something else".into());
    assert!(score(&g.truth, &bad, &rep).videos.wrong >= 1);
    let mut bad = plan.clone();
    if let Some(c) = bad.collections.iter_mut().find(|c| c.items.len() >= 2) {
        c.items.swap(0, 1);
        assert!(score(&g.truth, &bad, &rep).collections.wrong >= 1);
    }

    // A wrong value hidden under a flag is still wrong.
    let mut bad = plan.clone();
    let s = bad
        .subscriptions
        .iter_mut()
        .find(|s| s.next_renewal_at.is_some())
        .expect("active subscription");
    s.needs_human.push("anything".into());
    s.next_renewal_at = Some("2031-01-01T00:00:00Z".into());
    let sc = score(&g.truth, &bad, &rep);
    assert!(sc.renewals.wrong >= 1);

    // A member that does not exist.
    let mut bad = plan.clone();
    let mut ghost = bad.members[0].clone();
    ghost.email = "ghost@example.com".into();
    bad.members.push(ghost);
    assert!(score(&g.truth, &bad, &rep).members.wrong >= 1);
}

#[test]
fn clean_exports_come_through_whole() {
    for seed in 0..40 {
        let g = generate(&GenConfig {
            seed,
            members: 60,
            corrupt: false,
        });
        let (plan, rep) = mv(&g.bundle, &g.options);
        let s = score(&g.truth, &plan, &rep);
        assert_eq!(s.failures(), 0, "seed {seed}: {:?}", s.notes);
        assert_eq!(s.members.exact, s.members.total, "seed {seed}");
        assert_eq!(
            s.renewals.exact, s.renewals.total,
            "seed {seed}: {:?}",
            s.notes
        );
        assert_eq!(s.videos.exact, s.videos.total, "seed {seed}");
        assert_eq!(s.collections.exact, s.collections.total, "seed {seed}");
    }
}

#[test]
fn a_run_of_damaged_bundles_has_nothing_silently_wrong() {
    let mut total = studio_mover::check::Score::default();
    for seed in 0..120u64 {
        let g = generate(&GenConfig {
            seed: 900_000 + seed,
            members: 10 + (seed as usize * 7) % 150,
            corrupt: true,
        });
        let (plan, rep) = mv(&g.bundle, &g.options);
        total.add(&score(&g.truth, &plan, &rep));
    }
    assert_eq!(total.failures(), 0, "{:?}", total.notes);
    assert!(total.renewals.exact > 0 && total.renewals.flagged_expected > 0);
}
