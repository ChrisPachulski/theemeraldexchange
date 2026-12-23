//! One hand-written bundle per kind of damage, under `tests/fixtures/`.
//! Each test states what the mover must do with it.

use std::path::PathBuf;
use studio_mover::model::{PlanMember, PlanSubscription};
use studio_mover::report::Code;
use studio_mover::{DirBundle, ImportPlan, MoveReport, Options, run_move};

fn run(name: &str) -> (ImportPlan, MoveReport) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    assert!(dir.is_dir(), "missing fixture {name}");
    let (plan, rep) = run_move(
        &DirBundle(dir),
        &Options {
            tenant: "fixture".into(),
            ..Default::default()
        },
    )
    .expect("fixture readable");
    assert!(
        rep.reconciliation.all_balanced,
        "{name}: counts must add up"
    );
    (plan, rep)
}

fn sub<'a>(plan: &'a ImportPlan, email: &str) -> &'a PlanSubscription {
    let found: Vec<_> = plan
        .subscriptions
        .iter()
        .filter(|s| s.member_email == email)
        .collect();
    assert_eq!(found.len(), 1, "exactly one subscription for {email}");
    found[0]
}

fn member<'a>(plan: &'a ImportPlan, email: &str) -> &'a PlanMember {
    plan.members
        .iter()
        .find(|m| m.email == email)
        .unwrap_or_else(|| panic!("member {email} missing"))
}

fn has(rep: &MoveReport, code: Code) -> bool {
    rep.has(code)
}

/// The three members of the base export, exactly as written.
fn assert_base(plan: &ImportPlan) {
    assert_eq!(plan.members.len(), 3);
    let ann = sub(plan, "ann@example.com");
    assert_eq!(ann.status, "active");
    assert_eq!(ann.next_renewal_at.as_deref(), Some("2027-03-04T15:30:00Z"));
    assert_eq!(
        ann.provider_customer_id.as_deref(),
        Some("cus_AAAA1111BBBB22")
    );
    assert!(ann.billing_movable);
    assert!(ann.needs_human.is_empty());
    let bob = sub(plan, "bob@example.com");
    assert_eq!(bob.status, "canceled");
    assert_eq!(
        bob.next_renewal_at, None,
        "a canceled subscription never renews"
    );
    assert_eq!(bob.access_until.as_deref(), Some("2027-01-15T00:00:00Z"));
    assert_eq!(bob.billing_platform, "apple");
    assert!(!bob.billing_movable);
    let zoe = sub(plan, "zoe@example.com");
    assert_eq!(zoe.next_renewal_at.as_deref(), Some("2027-09-01T10:00:00Z"));
    assert_eq!(zoe.interval.as_deref(), Some("year"));
    assert_eq!(zoe.coupon.as_deref(), Some("WELCOME10"));
    let m = member(plan, "zoe@example.com");
    assert_eq!(m.first_name.as_deref(), Some("Zo\u{eb}"));
    assert_eq!(m.last_name.as_deref(), Some("M\u{fc}ller"));
    assert_eq!(m.created_at.as_deref(), Some("2021-05-06T07:08:09Z"));
    assert!(m.marketing_opt_in);
    assert!(!member(plan, "bob@example.com").marketing_opt_in);
}

#[test]
fn f01_clean() {
    let (plan, rep) = run("01_clean");
    assert_base(&plan);
    assert!(plan.complete);
    assert_eq!(plan.videos.len(), 3);
    let v = &plan.videos[0];
    assert_eq!(
        (v.title.as_deref(), v.duration_seconds, v.access.as_str()),
        (Some("Warm-up"), Some(601), "free")
    );
    assert_eq!(
        v.source_file.as_ref().map(|f| f.url.as_str()),
        Some("https://cdn.example.com/v/1/1080p.mp4")
    );
    assert_eq!(plan.videos[1].access, "paid");
    let order: Vec<&str> = plan.collections[0]
        .items
        .iter()
        .map(|i| i.source_id.as_str())
        .collect();
    assert_eq!(order, ["3", "1", "2"]);
    let monthly = plan
        .plans
        .iter()
        .find(|p| p.interval == "month")
        .expect("monthly plan");
    assert_eq!(
        (monthly.price_cents, monthly.currency.as_deref()),
        (Some(999), Some("USD"))
    );
    assert_eq!(
        sub(&plan, "ann@example.com").plan_id.as_deref(),
        Some(monthly.id.as_str())
    );
    assert_eq!(rep.by_outcome.get("needs_human"), None);
    assert_eq!(rep.by_outcome.get("not_moved"), None);
}

#[test]
fn f02_bom_and_mixed_newlines() {
    let (plan, rep) = run("02_bom_mixed_newlines");
    assert_base(&plan);
    assert_eq!(rep.files[0].encoding.as_deref(), Some("utf-8-bom"));
    assert_eq!(rep.files[0].blank_lines, 1);
}

#[test]
fn f03_semicolons_sep_hint_and_padding() {
    let (plan, rep) = run("03_semicolon_sep_hint_padding");
    assert_base(&plan);
    assert_eq!(rep.files[0].delimiter.as_deref(), Some("semicolon"));
    assert!(has(&rep, Code::TrailingDelimiters));
}

#[test]
fn f04_utf16_tab() {
    let (plan, rep) = run("04_utf16_tab");
    assert_eq!(plan.members.len(), 4);
    assert_eq!(rep.files[0].encoding.as_deref(), Some("utf-16le"));
    let li = member(&plan, "li@example.com");
    assert_eq!(li.first_name.as_deref(), Some("\u{674e}"));
    assert_eq!(li.last_name.as_deref(), Some("\u{1F600} Emoji"));
}

#[test]
fn f05_windows_1252() {
    let (plan, rep) = run("05_windows_1252");
    assert_base_names_latin(&plan);
    assert!(has(&rep, Code::RowNonUtf8));
}

fn assert_base_names_latin(plan: &ImportPlan) {
    assert_eq!(
        member(plan, "zoe@example.com").first_name.as_deref(),
        Some("Zo\u{eb}")
    );
    let r = member(plan, "renee@example.com");
    assert_eq!(r.first_name.as_deref(), Some("Ren\u{e9}e"));
    assert_eq!(r.last_name.as_deref(), Some("N\u{fa}\u{f1}ez"));
}

#[test]
fn f06_quoted_newlines_delimiters_unicode() {
    let (plan, rep) = run("06_quoted_newlines_delimiters_unicode");
    assert_eq!(plan.members.len(), 3);
    let ann = member(&plan, "ann@example.com");
    assert_eq!(ann.first_name.as_deref(), Some("Ann\nMarie"));
    assert_eq!(ann.last_name.as_deref(), Some("Smith, Jr."));
    let bob = member(&plan, "bob@example.com");
    assert_eq!(bob.first_name.as_deref(), Some("D\"Angelo"));
    assert_eq!(
        bob.last_name.as_deref(),
        Some("\u{645}\u{62d}\u{645}\u{62f}")
    );
    assert_eq!(
        member(&plan, "zoe@example.com").last_name.as_deref(),
        Some("Emma \u{1F600}")
    );
    assert!(!has(&rep, Code::RowStrayQuote) && !has(&rep, Code::RowTooFewFields));
    assert_eq!(plan.subscriptions.len(), 3);
    assert!(plan.subscriptions.iter().all(|s| s.needs_human.is_empty()));
}

#[test]
fn f07_unquoted_delimiter_with_one_possible_reading_is_repaired() {
    let (plan, rep) = run("07_unquoted_delimiter");
    assert!(has(&rep, Code::RowFieldsRejoined));
    let ann = member(&plan, "ann@example.com");
    assert_eq!(ann.last_name.as_deref(), Some("Smith, Jr."));
    assert!(ann.needs_human.is_empty());
    assert_eq!(
        sub(&plan, "ann@example.com").next_renewal_at.as_deref(),
        Some("2027-03-04T15:30:00Z")
    );
}

#[test]
fn f07b_unquoted_delimiter_between_two_names_keeps_dates_and_flags_the_name() {
    let (plan, rep) = run("07b_unquoted_delimiter_ambiguous_name");
    let ann = member(&plan, "ann@example.com");
    assert_eq!(
        (ann.first_name.as_deref(), ann.last_name.as_deref()),
        (None, None)
    );
    assert_eq!(ann.needs_human, ["name_unreadable"]);
    assert!(has(&rep, Code::MemberNameUnreadable));
    assert_eq!(
        sub(&plan, "ann@example.com").next_renewal_at.as_deref(),
        Some("2027-03-04T15:30:00Z")
    );
}

#[test]
fn f07c_a_wrong_reading_that_validates_does_not_win() {
    // The true reading has a status the mover does not know; shifting the
    // row by one puts "paid" under status, which validates. Neither is
    // taken: the member is kept by email and flagged.
    let (plan, rep) = run("07c_unquoted_delimiter_and_unknown_status");
    assert!(has(&rep, Code::RowAmbiguous));
    let ann = member(&plan, "ann@example.com");
    assert_eq!(
        ann.last_name, None,
        "the name must not come from a shifted reading"
    );
    assert_eq!(ann.needs_human, ["only_seen_in_damaged_rows"]);
    let s = sub(&plan, "ann@example.com");
    assert_ne!(s.status, "active");
    assert_eq!(s.next_renewal_at, None);
    assert!(!s.needs_human.is_empty());
    // The readable row is untouched.
    assert_eq!(
        sub(&plan, "bob@example.com").next_renewal_at.as_deref(),
        Some("2027-04-04T15:30:00Z")
    );
    assert_eq!(
        member(&plan, "bob@example.com").last_name.as_deref(),
        Some("Brown")
    );
}

#[test]
fn f08_excel_date_only_is_flagged_never_given_a_time() {
    let (plan, rep) = run("08_excel_date_only");
    for email in ["ann@example.com", "bob@example.com"] {
        let s = sub(&plan, email);
        assert_eq!(s.next_renewal_at, None);
        assert_eq!(s.access_until, None);
        assert!(!s.needs_human.is_empty());
    }
    assert_eq!(
        sub(&plan, "ann@example.com").needs_human,
        ["date_ambiguous_day_month"]
    );
    let bob = sub(&plan, "bob@example.com");
    assert_eq!(bob.needs_human, ["date_no_seconds"]);
    assert_eq!(bob.date_hint.as_deref(), Some("2027-03-04"));
    assert!(has(&rep, Code::DateUnusable));
    // The members themselves are moved.
    assert_eq!(plan.members.len(), 2);
    assert_eq!(
        member(&plan, "bob@example.com").created_on.as_deref(),
        Some("2021-05-06")
    );
}

#[test]
fn f09_slash_dates_settled_by_the_file_as_a_whole() {
    let (plan, rep) = run("09_slash_dates_day_first");
    assert!(
        rep.files[0]
            .date_order
            .as_deref()
            .is_some_and(|d| d.starts_with("day_first"))
    );
    assert!(has(&rep, Code::FileDateOrder));
    assert_eq!(
        sub(&plan, "ann@example.com").next_renewal_at.as_deref(),
        Some("2027-03-04T15:30:00Z")
    );
    assert_eq!(
        sub(&plan, "bob@example.com").next_renewal_at.as_deref(),
        Some("2027-06-05T08:00:00Z")
    );
}

#[test]
fn f10_slash_dates_the_file_cannot_settle_are_flagged() {
    let (plan, rep) = run("10_slash_dates_unresolved");
    assert!(
        rep.files[0]
            .date_order
            .as_deref()
            .is_some_and(|d| d.starts_with("unresolved"))
    );
    let ann = sub(&plan, "ann@example.com");
    assert_eq!(ann.next_renewal_at, None);
    assert_eq!(ann.needs_human, ["date_ambiguous_day_month"]);
    // 7/7 reads the same both ways.
    assert_eq!(
        sub(&plan, "bob@example.com").next_renewal_at.as_deref(),
        Some("2027-07-07T08:00:00Z")
    );
}

#[test]
fn f10b_both_orders_in_one_file_only_self_evident_dates_pass() {
    let (plan, rep) = run("10b_slash_dates_both_orders");
    assert!(
        rep.files[0]
            .date_order
            .as_deref()
            .is_some_and(|d| d.starts_with("conflict"))
    );
    assert_eq!(sub(&plan, "ann@example.com").next_renewal_at, None);
    assert_eq!(
        sub(&plan, "bob@example.com").next_renewal_at.as_deref(),
        Some("2027-12-25T08:00:00Z")
    );
}

#[test]
fn f10c_padded_rows_count_as_evidence() {
    // One unpadded row is day-first, a padded row is month-first: the file
    // has both orders, so 4/8 must not be read either way.
    let (plan, rep) = run("10c_padded_rows_are_evidence");
    assert!(
        rep.files[0]
            .date_order
            .as_deref()
            .is_some_and(|d| d.starts_with("conflict")),
        "{:?}",
        rep.files[0].date_order
    );
    assert!(has(&rep, Code::TrailingDelimiters));
    assert_eq!(
        sub(&plan, "ann@example.com").next_renewal_at.as_deref(),
        Some("2027-12-25T08:00:00Z")
    );
    assert_eq!(
        sub(&plan, "bob@example.com").next_renewal_at.as_deref(),
        Some("2027-12-25T08:00:00Z")
    );
    let zoe = sub(&plan, "zoe@example.com");
    assert_eq!(zoe.next_renewal_at, None);
    assert_eq!(zoe.needs_human, ["date_ambiguous_day_month"]);
}

#[test]
fn f11_times_without_zone_are_never_assumed() {
    let (plan, rep) = run("11_no_time_zone");
    assert!(has(&rep, Code::NaiveZoneMissing));
    for s in &plan.subscriptions {
        assert_eq!(s.next_renewal_at, None);
        assert_eq!(s.needs_human, ["date_no_time_zone"]);
    }
}

#[test]
fn f11b_zone_given_by_operator_and_clock_change_hours() {
    let (plan, rep) = run("11b_no_time_zone_operator_gave_zone");
    assert!(has(&rep, Code::NaiveZoneApplied));
    assert_eq!(
        sub(&plan, "ann@example.com").next_renewal_at.as_deref(),
        Some("2027-03-04T15:30:00Z")
    );
    assert_eq!(
        sub(&plan, "bob@example.com").needs_human,
        ["date_dst_ambiguous"]
    );
    assert_eq!(sub(&plan, "zoe@example.com").needs_human, ["date_dst_gap"]);
}

#[test]
fn f12_scientific_notation_and_leading_zeros() {
    let (plan, rep) = run("12_scientific_ids_leading_zeros");
    let ann = member(&plan, "ann@example.com");
    assert_eq!(ann.id_basis, "email");
    assert!(
        ann.source_customer_ids.is_empty(),
        "a rounded id is never reconstructed"
    );
    assert!(has(&rep, Code::CustomerIdUnusable));
    assert!(has(&rep, Code::ProductIdUnusable));
    assert_eq!(
        member(&plan, "bob@example.com").source_customer_ids,
        ["1002"]
    );
    assert_eq!(
        member(&plan, "zoe@example.com").source_customer_ids,
        ["1003"]
    );
    for s in &plan.subscriptions {
        assert_eq!(s.source_product_id.as_deref(), Some("501"));
        assert!(s.needs_human.is_empty());
        assert!(s.next_renewal_at.is_some());
    }
}

#[test]
fn f13_curly_quotes() {
    let (plan, _) = run("13_curly_quotes");
    let ann = member(&plan, "ann@example.com");
    assert_eq!(ann.first_name.as_deref(), Some("Ann"));
    assert_eq!(sub(&plan, "ann@example.com").status, "active");
}

#[test]
fn f14_columns_renamed_reordered_duplicated_missing() {
    let (plan, rep) = run("14_columns_renamed_reordered_duplicated_missing");
    for code in [
        Code::ColumnMissing,
        Code::ColumnDuplicated,
        Code::ColumnUnknown,
    ] {
        assert!(has(&rep, code), "{code:?}");
    }
    let ann = sub(&plan, "ann@example.com");
    assert_eq!(ann.next_renewal_at.as_deref(), Some("2027-03-04T15:30:00Z"));
    assert_eq!(member(&plan, "ann@example.com").id_basis, "email");
    // The two copies of the date column disagree for Bob.
    let bob = sub(&plan, "bob@example.com");
    assert_eq!(bob.next_renewal_at, None);
    assert!(
        bob.needs_human
            .iter()
            .any(|f| f == "row_duplicate_columns_disagree")
    );
    assert!(has(&rep, Code::RowColumnsDisagree));
}

#[test]
fn f14b_no_expiration_column_flags_every_subscription() {
    let (plan, rep) = run("14b_no_expiration_column");
    assert_eq!(sub(&plan, "ann@example.com").needs_human, ["date_missing"]);
    assert!(has(&rep, Code::DateMissing));
}

#[test]
fn f14c_file_without_header_moves_nothing_and_says_so() {
    let (plan, rep) = run("14c_no_header");
    assert!(plan.members.is_empty());
    assert!(has(&rep, Code::FileNoHeader));
    assert_eq!(rep.reconciliation.members.not_moved, 2);
}

#[test]
fn f15_duplicate_members() {
    let (plan, rep) = run("15_duplicate_members");
    // ann, ann+news, a.nn and bob are four people; case and spaces are not.
    let emails: Vec<&str> = plan.members.iter().map(|m| m.email.as_str()).collect();
    assert_eq!(
        emails,
        [
            "a.nn@example.com",
            "ann+news@example.com",
            "ann@example.com",
            "bob@example.com"
        ]
    );
    let ann = member(&plan, "ann@example.com");
    assert_eq!(ann.source_customer_ids, ["1001", "2001"]);
    assert!(has(&rep, Code::MemberMerged));
    assert!(has(&rep, Code::DuplicateRow));
    let ann_subs: Vec<_> = plan
        .subscriptions
        .iter()
        .filter(|s| s.member_email == "ann@example.com")
        .collect();
    assert_eq!(ann_subs.len(), 2, "one member, two products");
    assert!(
        ann_subs
            .iter()
            .all(|s| s.needs_human.is_empty() && s.next_renewal_at.is_some())
    );
    // Bob's two rows give different end dates: flagged, no date.
    let bob = sub(&plan, "bob@example.com");
    assert_eq!(bob.needs_human, ["conflicting_rows"]);
    assert_eq!(bob.access_until, None);
    assert!(has(&rep, Code::ConflictingRows));
}

#[test]
fn f16_statuses() {
    let (plan, rep) = run("16_statuses");
    let s = |e: &str| sub(&plan, e);
    assert_eq!(
        s("active@example.com").next_renewal_at.as_deref(),
        Some("2027-03-04T15:30:00Z")
    );
    let c = s("cancel-in-period@example.com");
    assert_eq!(
        (
            c.status.as_str(),
            c.next_renewal_at.as_deref(),
            c.access_until.as_deref()
        ),
        ("canceled", None, Some("2027-01-10T00:00:00Z"))
    );
    let c = s("cancel-lapsed@example.com");
    assert_eq!(
        (
            c.status.as_str(),
            c.next_renewal_at.as_deref(),
            c.access_until.as_deref()
        ),
        ("canceled", None, Some("2026-11-01T00:00:00Z"))
    );
    assert_eq!(s("expired@example.com").status, "expired");
    assert_eq!(s("expired@example.com").next_renewal_at, None);
    let p = s("paused@example.com");
    assert_eq!(
        (p.status.as_str(), p.next_renewal_at.as_deref()),
        ("paused", None)
    );
    let t = s("trial@example.com");
    assert_eq!(
        (t.status.as_str(), t.next_renewal_at.as_deref()),
        ("trialing", Some("2026-12-30T09:00:00Z"))
    );
    let g = s("comped@example.com");
    assert_eq!(
        (
            g.status.as_str(),
            g.next_renewal_at.as_deref(),
            g.access_until.as_deref()
        ),
        ("comped", None, None)
    );
    assert!(g.needs_human.is_empty());
    let gift = s("gift@example.com");
    assert_eq!(
        (
            gift.status.as_str(),
            gift.next_renewal_at.as_deref(),
            gift.access_until.as_deref()
        ),
        ("comped", None, Some("2027-06-01T00:00:00Z"))
    );
    // A renewal date in the past is kept exactly and pointed out.
    assert_eq!(
        s("overdue@example.com").next_renewal_at.as_deref(),
        Some("2026-12-01T00:00:00Z")
    );
    assert!(has(&rep, Code::RenewalInPast));
    let w = s("weird@example.com");
    assert_eq!(
        (w.status.as_str(), w.next_renewal_at.as_deref()),
        ("unknown", None)
    );
    assert_eq!(w.needs_human, ["status_unknown"]);
    assert_eq!(member(&plan, "follower@example.com").status, "registered");
    assert!(
        plan.subscriptions
            .iter()
            .all(|x| x.member_email != "follower@example.com")
    );
    // Rentals: the live one moves with its expiry, the finished one does not.
    let kinds: Vec<(&str, &str, Option<&str>)> = plan
        .purchases
        .iter()
        .map(|p| {
            (
                p.member_email.as_str(),
                p.kind.as_str(),
                p.expires_at.as_deref(),
            )
        })
        .collect();
    assert!(kinds.contains(&(
        "renter-live@example.com",
        "rental",
        Some("2026-12-25T00:00:00Z")
    )));
    assert!(kinds.contains(&("buyer@example.com", "purchase", None)));
    assert!(!kinds.iter().any(|k| k.0 == "renter-over@example.com"));
    assert!(has(&rep, Code::RentalExpired));
    assert!(!s("apple@example.com").billing_movable);
    assert_eq!(s("apple@example.com").billing_platform, "apple");
    assert_eq!(
        member(&plan, "cancel-in-period@example.com").status,
        "canceled"
    );
    assert_eq!(member(&plan, "expired@example.com").status, "lapsed");
    assert_eq!(member(&plan, "buyer@example.com").status, "buyer");
}

#[test]
fn f17_truncated_last_line() {
    let (plan, rep) = run("17_truncated_last_line");
    assert!(has(&rep, Code::RowTruncated));
    // The cut-off address looks valid; it must not pass as a clean member.
    let cut = member(&plan, "zoe@example.co");
    assert_eq!(cut.needs_human, ["only_seen_in_damaged_rows"]);
    assert!(
        plan.subscriptions
            .iter()
            .filter(|s| s.member_email == "zoe@example.co")
            .all(|s| !s.needs_human.is_empty() && s.next_renewal_at.is_none())
    );
    assert!(member(&plan, "ann@example.com").needs_human.is_empty());
}

#[test]
fn f17b_no_final_newline_flags_only_the_last_row() {
    let (plan, rep) = run("17b_no_final_newline");
    assert!(has(&rep, Code::RowTruncated));
    assert!(sub(&plan, "ann@example.com").needs_human.is_empty());
    assert!(!sub(&plan, "bob@example.com").needs_human.is_empty());
}

#[test]
fn f18_json_pages_missing_duplicated_nulls() {
    let (plan, rep) = run("18_json_pages_missing_duplicated_nulls");
    assert!(!plan.complete, "a missing page makes the export incomplete");
    for code in [
        Code::JsonPageMissing,
        Code::JsonPageDuplicate,
        Code::VideoDuplicate,
        Code::VideoMissing,
        Code::VideoNoTitle,
        Code::VideoNoDuration,
        Code::VideoNoSource,
        Code::VideoNoId,
        Code::JsonNullEntry,
        Code::CollectionItemsMissing,
        Code::ProductNoPrice,
        Code::PriceRepaired,
        Code::PriceUnusable,
        Code::PriceCurrencyMismatch,
    ] {
        assert!(has(&rep, code), "{code:?}");
    }
    let ids: Vec<&str> = plan.videos.iter().map(|v| v.source_id.as_str()).collect();
    assert_eq!(ids, ["1", "2", "5", "6"]);
    assert_eq!(plan.videos[2].needs_human, ["video_no_title"]);
    assert_eq!(
        plan.videos[3].needs_human,
        ["video_no_duration", "video_no_source"]
    );
    // The collection keeps the place of the video that is not in the export.
    let all = &plan.collections[0];
    let items: Vec<(&str, bool)> = all
        .items
        .iter()
        .map(|i| (i.source_id.as_str(), i.present))
        .collect();
    assert_eq!(items, [("2", true), ("4", false), ("1", true)]);
    assert_eq!(
        plan.collections[1].needs_human,
        ["collection_items_missing"]
    );
    let price = |product: &str, interval: &str| {
        let pid = &plan
            .products
            .iter()
            .find(|p| p.source_id == product)
            .expect("product")
            .id;
        plan.plans
            .iter()
            .find(|p| &p.product_id == pid && p.interval == interval)
            .map(|p| (p.price_cents, p.currency.clone(), p.needs_human.is_empty()))
    };
    assert_eq!(
        price("501", "month"),
        Some((Some(999), Some("EUR".into()), true))
    );
    assert_eq!(
        price("501", "year"),
        Some((Some(9900), Some("EUR".into()), true))
    );
    assert_eq!(
        price("502", "month"),
        Some((None, Some("USD".into()), false))
    );
    assert_eq!(price("503", "month"), Some((None, None, false)));
    assert_eq!(price("504", "month"), None);
    assert_eq!(
        price("505", "month"),
        Some((Some(999), Some("USD".into()), true))
    );
}

#[test]
fn f19_transactions_as_second_opinion() {
    let (plan, rep) = run("19_transactions_second_opinion");
    // Date-only in the customers file, exact and consistent in transactions.
    let ann = sub(&plan, "ann@example.com");
    assert_eq!(ann.next_renewal_at.as_deref(), Some("2027-03-04T15:30:00Z"));
    assert!(ann.needs_human.is_empty());
    assert!(has(&rep, Code::DateFromTransactions));
    // Two exact but different dates.
    let bob = sub(&plan, "bob@example.com");
    assert_eq!(bob.needs_human, ["date_conflicts_with_transactions"]);
    assert_eq!(bob.next_renewal_at, None);
    // The transactions time has no zone: not usable.
    assert_eq!(
        sub(&plan, "zoe@example.com").needs_human,
        ["date_ambiguous_day_month"]
    );
    // The transactions date matches neither reading of 6/1/27.
    assert_eq!(
        sub(&plan, "li@example.com").needs_human,
        ["date_conflicts_with_transactions"]
    );
}

#[test]
fn f20_stray_quote_does_not_swallow_other_rows() {
    let (plan, rep) = run("20_stray_quote");
    assert!(has(&rep, Code::RowStrayQuote));
    assert_eq!(plan.members.len(), 3);
    assert!(!sub(&plan, "ann@example.com").needs_human.is_empty());
    assert_eq!(
        sub(&plan, "bob@example.com").access_until.as_deref(),
        Some("2027-01-15T00:00:00Z")
    );
    assert_eq!(
        sub(&plan, "zoe@example.com").next_renewal_at.as_deref(),
        Some("2027-09-01T10:00:00Z")
    );
}

#[test]
fn f21_unquoted_line_break_is_rejoined() {
    let (plan, rep) = run("21_unquoted_line_break");
    assert!(has(&rep, Code::RowLinesRejoined));
    assert_base(&plan);
}

#[test]
fn f22_bad_emails_and_shared_ids() {
    let (plan, rep) = run("22_bad_emails_shared_ids");
    assert!(has(&rep, Code::EmailMissing));
    assert!(has(&rep, Code::EmailInvalid));
    assert_eq!(rep.reconciliation.members.not_moved, 2);
    assert_eq!(plan.members.len(), 2);
    for m in &plan.members {
        assert_eq!(m.needs_human, ["customer_id_conflict"]);
        assert_eq!(m.id_basis, "email");
    }
    assert_ne!(plan.members[0].id, plan.members[1].id);
}
