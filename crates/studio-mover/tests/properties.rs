//! Property tests: the CSV reader and the mover never panic and never lose
//! a line or a row without accounting for it.

use proptest::prelude::*;
use studio_mover::check::{GenConfig, generate, score};
use studio_mover::csv::{CsvReader, Record, write_field};
use studio_mover::people::customers_header_score;
use studio_mover::{MemBundle, Options, run_move};

fn read_all(bytes: &[u8]) -> (Vec<Record>, studio_mover::csv::LineStats) {
    let mut r = CsvReader::new(bytes, &customers_header_score).expect("in-memory read");
    let mut out = Vec::new();
    while let Some(rec) = r.next_record().expect("in-memory read") {
        if out.is_empty() {
            r.set_expected(rec.fields.len());
        }
        out.push(rec);
    }
    (out, r.stats())
}

/// Bytes that look like CSV often enough to reach the interesting paths.
fn csvish() -> impl Strategy<Value = Vec<u8>> {
    let piece = prop_oneof![
        Just(b",".to_vec()),
        Just(b";".to_vec()),
        Just(b"\t".to_vec()),
        Just(b"\"".to_vec()),
        Just(b"\"\"".to_vec()),
        Just(b"\n".to_vec()),
        Just(b"\r\n".to_vec()),
        Just(b"\r".to_vec()),
        Just(b"email".to_vec()),
        Just(b"customer_id".to_vec()),
        Just(b"expiration_date".to_vec()),
        Just(b"a@example.com".to_vec()),
        Just(b"2027-03-04T15:30:00Z".to_vec()),
        Just(b"3/4/27".to_vec()),
        Just(b"enabled".to_vec()),
        Just(vec![0xEF, 0xBB, 0xBF]),
        Just(vec![0xFF, 0xFE]),
        Just(vec![0xE9]),
        Just(vec![0x93]),
        Just("\u{1F600}".as_bytes().to_vec()),
        Just(vec![0]),
        proptest::collection::vec(any::<u8>(), 0..6),
        "[a-z0-9 @.]{0,8}".prop_map(|s| s.into_bytes()),
    ];
    proptest::collection::vec(piece, 0..80).prop_map(|v| v.concat())
}

fn account(bytes: &[u8]) {
    let (recs, st) = read_all(bytes);
    let covered: u64 = recs.iter().map(|r| r.line_end - r.line_start + 1).sum();
    assert_eq!(
        covered + st.blank_lines + st.hint_lines,
        st.physical_lines,
        "every physical line belongs to exactly one record or is blank"
    );
    let mut next = 1;
    for r in &recs {
        assert!(r.line_start >= next && r.line_end >= r.line_start);
        next = r.line_end + 1;
    }
    assert_eq!(recs.len() as u64, st.records);
}

const HEADER: [&str; 6] = [
    "customer_id",
    "email",
    "first_name",
    "last_name",
    "status",
    "expiration_date",
];

fn field() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9 @._-]{0,10}",
        Just("Smith, Jr.".to_string()),
        Just("D\"Angelo".to_string()),
        Just("a;b|c\td".to_string()),
        Just("\u{645}\u{62d}\u{645}\u{62f}".to_string()),
        Just("Emma \u{1F600}".to_string()),
        Just("  padded  ".to_string()),
        Just("\"quoted\"".to_string()),
        Just(String::new()),
    ]
}

fn render(rows: &[Vec<String>], delim: char, quote_all: bool, eol: &str) -> Vec<u8> {
    let mut out = String::new();
    let header: Vec<String> = HEADER.iter().map(|h| h.to_string()).collect();
    for row in std::iter::once(&header).chain(rows.iter()) {
        for (i, f) in row.iter().enumerate() {
            if i > 0 {
                out.push(delim);
            }
            write_field(&mut out, f, delim, quote_all);
        }
        out.push_str(eol);
    }
    out.into_bytes()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, .. ProptestConfig::default() })]

    #[test]
    fn reader_never_panics_and_accounts_for_every_line(bytes in csvish()) {
        account(&bytes);
    }

    #[test]
    fn reader_survives_raw_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..600)) {
        account(&bytes);
    }

    #[test]
    fn well_formed_tables_round_trip(
        rows in proptest::collection::vec(proptest::collection::vec(field(), 6), 0..12),
        delim in prop_oneof![Just(','), Just(';'), Just('\t'), Just('|')],
        quote_all in any::<bool>(),
        eol in prop_oneof![Just("\n"), Just("\r\n"), Just("\r")],
    ) {
        // A row of nothing but empty fields is a blank line in some dialects.
        let rows: Vec<Vec<String>> = rows.into_iter().filter(|r| r.iter().any(|f| !f.trim().is_empty())).collect();
        let bytes = render(&rows, delim, quote_all, eol);
        let (recs, _) = read_all(&bytes);
        prop_assert_eq!(recs.len(), rows.len() + 1);
        for (rec, row) in recs.iter().skip(1).zip(&rows) {
            prop_assert_eq!(&rec.fields, row);
            prop_assert!(!rec.stray_quote);
        }
    }

    #[test]
    fn line_breaks_inside_quotes_never_yield_a_wrong_unflagged_row(
        rows in proptest::collection::vec(proptest::collection::vec(prop_oneof![field(), Just("two\nlines".to_string()), Just("a,b\nc".to_string())], 6), 1..10),
        delim in prop_oneof![Just(','), Just(';')],
    ) {
        let rows: Vec<Vec<String>> = rows.into_iter().filter(|r| r.iter().any(|f| !f.trim().is_empty())).collect();
        let bytes = render(&rows, delim, false, "\n");
        account(&bytes);
        let (recs, _) = read_all(&bytes);
        // Every record that is not flagged and has the right width is one of
        // the rows, in order.
        let mut it = rows.iter();
        for rec in recs.iter().skip(1).filter(|r| !r.stray_quote && r.fields.len() == 6) {
            prop_assert!(it.any(|row| row == &rec.fields), "unflagged record {:?} is not a row of the table", rec.fields);
        }
    }

    #[test]
    fn mover_never_panics_and_always_balances(bytes in csvish(), with_header in any::<bool>()) {
        let mut file = Vec::new();
        if with_header {
            file.extend_from_slice(b"customer_id,email,status,frequency,product_id,expiration_date\n");
        }
        file.extend_from_slice(&bytes);
        let mut b = MemBundle::default();
        b.0.insert("customers.csv".into(), file.clone());
        b.0.insert("transactions.csv".into(), file.clone());
        b.0.insert("videos.json".into(), file);
        let (plan, rep) = run_move(&b, &Options { tenant: "p".into(), ..Default::default() }).expect("in-memory");
        prop_assert!(rep.reconciliation.all_balanced);
        // Nothing in the plan may be flagged without a report entry.
        let flagged = plan.members.iter().filter(|m| !m.needs_human.is_empty()).count()
            + plan.subscriptions.iter().filter(|s| !s.needs_human.is_empty()).count();
        prop_assert!(flagged == 0 || !rep.entries.is_empty());
    }
}

/// JSON shaped loosely like API pages, with every kind of wrong value.
fn jsonish() -> impl Strategy<Value = serde_json::Value> {
    use serde_json::{Value, json};
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        any::<f64>().prop_map(|f| json!(f)),
        Just(json!(18446744073709551615u64)),
        "[a-z0-9:/?=&._$, -]{0,20}".prop_map(Value::from),
        Just(json!("https://api.vhx.tv/videos?page=18446744073709551615")),
        Just(json!("https://api.vhx.tv/collections/7/items?page=2")),
        Just(json!("99999999999999999:99:99")),
        Just(json!("2027-03-04T15:30:00Z")),
        Just(json!("$9.99")),
    ];
    let key = prop_oneof![
        Just("id".to_string()),
        Just("_embedded".to_string()),
        Just("_links".to_string()),
        Just("videos".to_string()),
        Just("products".to_string()),
        Just("collections".to_string()),
        Just("items".to_string()),
        Just("self".to_string()),
        Just("next".to_string()),
        Just("last".to_string()),
        Just("href".to_string()),
        Just("total".to_string()),
        Just("price".to_string()),
        Just("monthly".to_string()),
        Just("cents".to_string()),
        Just("currency".to_string()),
        Just("formatted".to_string()),
        Just("duration".to_string()),
        Just("seconds".to_string()),
        Just("title".to_string()),
        Just("name".to_string()),
        Just("files".to_string()),
        Just("source".to_string()),
        Just("plans".to_string()),
        Just("scheduled_at".to_string()),
        Just("items_count".to_string()),
        Just("type".to_string()),
        Just("updated_at".to_string()),
        "[a-z_]{1,6}",
    ];
    leaf.prop_recursive(5, 80, 8, move |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..6).prop_map(Value::from),
            proptest::collection::vec((key.clone(), inner), 0..8)
                .prop_map(|kv| Value::Object(kv.into_iter().collect())),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1500, .. ProptestConfig::default() })]

    #[test]
    fn catalogue_never_panics_and_always_balances(a in jsonish(), b in jsonish(), c in jsonish()) {
        let mut bundle = MemBundle::default();
        for (name, v) in [("videos.json", &a), ("products_2.json", &b), ("collections.json", &c), ("collection_7_items.json", &a), ("other.json", &b)] {
            bundle.0.insert(name.into(), serde_json::to_vec(v).expect("json"));
        }
        let (plan, rep) = run_move(&bundle, &Options { tenant: "p".into(), ..Default::default() }).expect("in-memory");
        prop_assert!(rep.reconciliation.all_balanced);
        // A video in the plan always has an id, and flagged ones are reported.
        for v in &plan.videos {
            prop_assert!(!v.source_id.is_empty());
            prop_assert!(v.needs_human.is_empty() || rep.entries.iter().any(|e| e.source_ref.as_deref() == Some(v.source_id.as_str())));
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 300, .. ProptestConfig::default() })]

    /// Flip, drop or insert bytes anywhere in a generated export: the mover
    /// must still account for every row.
    #[test]
    fn mover_balances_on_mutated_exports(seed in 0u64..5000, edits in proptest::collection::vec((any::<u32>(), any::<u8>(), 0u8..3), 1..12)) {
        let g = generate(&GenConfig { seed, members: 25, corrupt: true });
        let mut b = g.bundle.clone();
        for name in ["customers.csv", "videos_page_1.json"] {
            if let Some(bytes) = b.0.get_mut(name) {
                for (pos, byte, kind) in &edits {
                    if bytes.is_empty() { break; }
                    let i = *pos as usize % bytes.len();
                    match kind {
                        0 => bytes[i] = *byte,
                        1 => { bytes.remove(i); }
                        _ => bytes.insert(i, *byte),
                    }
                }
            }
        }
        let (_, rep) = run_move(&b, &g.options).expect("in-memory");
        prop_assert!(rep.reconciliation.all_balanced);
    }

    /// The generator and scorer themselves: small bundles must score clean.
    #[test]
    fn generated_bundles_have_nothing_silently_wrong(seed in 0u64..1_000_000, members in 1usize..60) {
        let g = generate(&GenConfig { seed, members, corrupt: true });
        let (plan, rep) = run_move(&g.bundle, &g.options).expect("in-memory");
        let s = score(&g.truth, &plan, &rep);
        prop_assert_eq!(s.failures(), 0, "seed {} members {}: {:?} classes {:?}", seed, members, s.notes, g.classes);
    }
}
