//! Orchestration: bundle in, plan and report out.

use crate::bundle::Bundle;
use crate::catalog::{Catalog, PageKind, classify};
use crate::dates;
use crate::model::{ImportPlan, PLAN_SCHEMA_VERSION};
use crate::people::{People, PeopleOptions};
use crate::report::{Code, Entity, FileReport, MoveReport, REPORT_SCHEMA_VERSION};
use chrono_tz::Tz;
use serde_json::Value;
use std::io::{self, Read};

/// What the operator tells the mover.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Tenant the plan is for. Part of every id.
    pub tenant: String,
    /// Zone of zone-less times in customers files. `None`: such times are
    /// flagged, never assumed.
    pub customers_naive_tz: Option<Tz>,
    /// Zone of zone-less times in transactions files.
    pub transactions_naive_tz: Option<Tz>,
    /// When the export was taken (seconds since the epoch). Used only to
    /// leave out expired rentals and to point out overdue renewals.
    pub as_of: Option<i64>,
}

fn file_kind(name: &str) -> &'static str {
    let l = name.to_ascii_lowercase();
    let base = l.rsplit('/').next().unwrap_or(&l);
    let ext = base.rsplit('.').next().unwrap_or("");
    if base == "manifest.json" {
        "manifest"
    } else if ext == "json" {
        "json"
    } else if matches!(ext, "csv" | "tsv" | "txt") {
        if base.contains("transaction") || base.contains("subscription") || base.contains("payment")
        {
            "transactions"
        } else if base.contains("customer")
            || base.contains("subscriber")
            || base.contains("member")
            || base.contains("user")
        {
            "customers"
        } else {
            "ignored"
        }
    } else {
        "ignored"
    }
}

/// Read `manifest.json` settings into options the operator did not set.
fn apply_manifest(v: &Value, opts: &mut Options, rep: &mut MoveReport, name: &str) {
    let tz = |key: &str, rep: &mut MoveReport| -> Option<Tz> {
        let s = v.get(key)?.as_str()?;
        match s.parse::<Tz>() {
            Ok(t) => Some(t),
            Err(_) => {
                rep.add(
                    Entity::File,
                    Code::FileUnreadable,
                    None,
                    Some(name),
                    None,
                    None,
                    format!("{key}: unknown time zone {s}"),
                );
                None
            }
        }
    };
    if opts.customers_naive_tz.is_none() {
        opts.customers_naive_tz = tz("customers_naive_tz", rep);
    }
    if opts.transactions_naive_tz.is_none() {
        opts.transactions_naive_tz = tz("transactions_naive_tz", rep);
    }
    if opts.as_of.is_none()
        && let Some(s) = v.get("exported_at").and_then(Value::as_str)
    {
        opts.as_of = dates::parse_utc(s);
    }
}

/// Run the mover over a bundle. Never fails on content; I/O errors on
/// individual files are reported and the plan is marked incomplete.
pub fn run_move(bundle: &dyn Bundle, options: &Options) -> io::Result<(ImportPlan, MoveReport)> {
    let mut opts = options.clone();
    let mut rep = MoveReport {
        schema_version: REPORT_SCHEMA_VERSION,
        tenant: opts.tenant.clone(),
        complete: true,
        ..Default::default()
    };
    let mut plan = ImportPlan {
        schema_version: PLAN_SCHEMA_VERSION,
        tenant: opts.tenant.clone(),
        source: "vimeo_ott".into(),
        complete: true,
        ..Default::default()
    };
    let files = bundle.files()?;
    let mut complete = true;
    // What each file is: by its name, and for delimited files by its header
    // when the name does not settle it.
    let kinds: Vec<&'static str> = files
        .iter()
        .map(|f| {
            let by_name = file_kind(f);
            let l = f.to_ascii_lowercase();
            if !(l.ends_with(".csv") || l.ends_with(".tsv") || l.ends_with(".txt")) {
                return by_name;
            }
            match (
                by_name,
                crate::people::sniff_csv(bundle, f).unwrap_or("unknown"),
            ) {
                (_, "customers") => "customers",
                (_, "transactions") => "transactions",
                (k, _) => k,
            }
        })
        .collect();
    let of_kind = |k: &'static str| {
        files
            .iter()
            .zip(&kinds)
            .filter(move |(_, kind)| **kind == k)
            .map(|(f, _)| f)
    };
    // Manifest first.
    for name in of_kind("manifest") {
        let mut buf = Vec::new();
        let parsed = bundle
            .open(name)
            .and_then(|mut r| r.read_to_end(&mut buf))
            .ok()
            .and_then(|_| serde_json::from_slice::<Value>(strip_bom(&buf)).ok());
        match parsed {
            Some(v) => apply_manifest(&v, &mut opts, &mut rep, name),
            None => rep.add(
                Entity::File,
                Code::FileUnreadable,
                None,
                Some(name),
                None,
                None,
                "manifest",
            ),
        }
        rep.files.push(FileReport {
            name: name.clone(),
            kind: "manifest".into(),
            ..Default::default()
        });
    }
    rep.as_of = opts.as_of.map(dates::fmt_utc);
    // Catalogue.
    let mut catalog = Catalog::new(&opts.tenant);
    for name in of_kind("json") {
        let mut buf = Vec::new();
        let read = bundle.open(name).and_then(|mut r| r.read_to_end(&mut buf));
        let root: Option<Value> = read
            .ok()
            .and_then(|_| serde_json::from_slice(strip_bom(&buf)).ok());
        let Some(root) = root else {
            complete = false;
            rep.add(
                Entity::File,
                Code::FileUnreadable,
                None,
                Some(name),
                None,
                None,
                "not valid JSON",
            );
            rep.files.push(FileReport {
                name: name.clone(),
                kind: "unreadable".into(),
                ..Default::default()
            });
            continue;
        };
        let (kind, list) = classify(name, &root);
        rep.files.push(FileReport {
            name: name.clone(),
            kind: kind.name().into(),
            rows: list.len() as u64,
            ..Default::default()
        });
        match kind {
            PageKind::Unknown => rep.add(Entity::File, Code::FileIgnored, None, Some(name), None, None, ""),
            PageKind::Customers => rep.add(Entity::File, Code::FileIgnored, None, Some(name), None, None, "customer JSON is not read; members come from the customers CSV, which carries status and dates"),
            _ => catalog.add_page(name, &root, &kind, list, &mut rep),
        }
    }
    for name in of_kind("ignored") {
        rep.add(
            Entity::File,
            Code::FileIgnored,
            None,
            Some(name),
            None,
            None,
            "",
        );
        rep.files.push(FileReport {
            name: name.clone(),
            kind: "ignored".into(),
            ..Default::default()
        });
    }
    // People.
    let mut people = People::new(
        &opts.tenant,
        PeopleOptions {
            customers_naive_tz: opts.customers_naive_tz,
            transactions_naive_tz: opts.transactions_naive_tz,
            as_of: opts.as_of,
        },
    );
    for name in of_kind("transactions") {
        if let Err(e) = people.read_transactions(bundle, name, &mut rep) {
            rep.add(
                Entity::File,
                Code::FileUnreadable,
                None,
                Some(name),
                None,
                None,
                e.to_string(),
            );
        }
    }
    for name in of_kind("customers") {
        if let Err(e) = people.read_customers(bundle, name, &mut catalog, &mut rep) {
            complete = false;
            rep.add(
                Entity::File,
                Code::FileUnreadable,
                None,
                Some(name),
                None,
                None,
                e.to_string(),
            );
        }
    }
    let (t_members, t_ent) = people.finish(&mut catalog, &mut plan, &mut rep);
    let (cat_complete, [tv, tp, tc]) = catalog.finish(&mut plan, &mut rep);
    complete &= cat_complete;
    plan.complete = complete;
    rep.complete = complete;
    rep.reconciliation.videos = tv;
    rep.reconciliation.products = tp;
    rep.reconciliation.collections = tc;
    rep.reconciliation.members = t_members;
    rep.reconciliation.entitlements = t_ent;
    rep.reconciliation.all_balanced =
        tv.balanced && tp.balanced && tc.balanced && t_members.balanced && t_ent.balanced;
    Ok((plan, rep))
}

fn strip_bom(b: &[u8]) -> &[u8] {
    b.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(b)
}
