//! Scorer: compare a plan and report with the truth.

use super::{Expect, Truth};
use crate::dates::fmt_utc;
use crate::ids::stable_id;
use crate::model::ImportPlan;
use crate::report::MoveReport;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Counts for one kind of thing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cat {
    /// Things in the truth.
    pub total: u64,
    /// In the plan, unflagged, every value right.
    pub exact: u64,
    /// Truth says unrecoverable; the mover flagged or reported it.
    pub flagged_expected: u64,
    /// Truth says "exact or flagged"; the mover flagged it.
    pub flagged_allowed: u64,
    /// How many things the truth marked "exact or flagged" (damaged rows
    /// that are repairable in some cases only).
    pub damaged_total: u64,
    /// Truth says recoverable; the mover flagged it anyway (not wrong, but a
    /// miss).
    pub over_flagged: u64,
    /// Truth says unrecoverable; the mover has it unflagged and right.
    pub unexpected_exact: u64,
    /// Unflagged and wrong, a wrong value under a flag, lost without a
    /// report, or an unflagged thing that does not exist. Must be 0.
    pub wrong: u64,
}

impl Cat {
    /// Add another count.
    pub fn add(&mut self, o: &Cat) {
        self.total += o.total;
        self.exact += o.exact;
        self.flagged_expected += o.flagged_expected;
        self.flagged_allowed += o.flagged_allowed;
        self.damaged_total += o.damaged_total;
        self.over_flagged += o.over_flagged;
        self.unexpected_exact += o.unexpected_exact;
        self.wrong += o.wrong;
    }

    /// Exact share of the things that were recoverable (percent).
    pub fn exact_pct(&self) -> f64 {
        let recoverable = self.total - self.flagged_expected;
        if recoverable == 0 {
            100.0
        } else {
            100.0 * (self.exact + self.unexpected_exact) as f64 / recoverable as f64
        }
    }
}

/// Result for one bundle.
#[derive(Debug, Clone, Default)]
pub struct Score {
    /// Videos.
    pub videos: Cat,
    /// Collections and their order.
    pub collections: Cat,
    /// Plan prices.
    pub prices: Cat,
    /// Members.
    pub members: Cat,
    /// Subscriptions and rentals: status and dates.
    pub renewals: Cat,
    /// One-off purchases.
    pub purchases: Cat,
    /// Flagged plan entities with no report entry pointing at them.
    pub unreported_flags: u64,
    /// Reconciliation equations that do not hold.
    pub unbalanced: u64,
    /// The export was incomplete but the plan says complete.
    pub completeness_wrong: u64,
    /// First few problems, for debugging.
    pub notes: Vec<String>,
}

impl Score {
    /// Add another score.
    pub fn add(&mut self, o: &Score) {
        self.videos.add(&o.videos);
        self.collections.add(&o.collections);
        self.prices.add(&o.prices);
        self.members.add(&o.members);
        self.renewals.add(&o.renewals);
        self.purchases.add(&o.purchases);
        self.unreported_flags += o.unreported_flags;
        self.unbalanced += o.unbalanced;
        self.completeness_wrong += o.completeness_wrong;
        for n in &o.notes {
            if self.notes.len() < 20 {
                self.notes.push(n.clone());
            }
        }
    }

    /// Total of everything that must be zero.
    pub fn failures(&self) -> u64 {
        self.videos.wrong
            + self.collections.wrong
            + self.prices.wrong
            + self.members.wrong
            + self.renewals.wrong
            + self.purchases.wrong
            + self.unreported_flags
            + self.unbalanced
            + self.completeness_wrong
    }
}

/// Read an id from JSON (number, integral float, or digits in a string).
pub fn value_id(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && *f >= 0.0)
                .map(|f| f as u64)
        }),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

enum Seen {
    Absent,
    Flagged(bool),
    Clean(bool),
}

fn judge(
    cat: &mut Cat,
    notes: &mut Vec<String>,
    what: &str,
    expect: Expect,
    seen: Seen,
    absent_ok: bool,
) {
    cat.total += 1;
    if expect == Expect::Either {
        cat.damaged_total += 1;
    }
    let mut wrong = |cat: &mut Cat, why: &str| {
        cat.wrong += 1;
        if notes.len() < 20 {
            notes.push(format!("{what}: {why} (expected {expect:?})"));
        }
    };
    match (expect, seen) {
        (Expect::Exact | Expect::Either, Seen::Clean(true)) => cat.exact += 1,
        (_, Seen::Clean(false)) => wrong(cat, "unflagged and wrong"),
        (_, Seen::Flagged(false)) => wrong(cat, "flagged but carries a wrong value"),
        (Expect::Exact, Seen::Flagged(true)) => {
            cat.over_flagged += 1;
            if notes.len() < 20 {
                notes.push(format!(
                    "(miss, not a failure) {what}: recoverable but flagged"
                ));
            }
        }
        (Expect::Exact, Seen::Absent) => wrong(cat, "missing from the plan"),
        (Expect::MustFlag, Seen::Clean(true)) => cat.unexpected_exact += 1,
        (Expect::MustFlag, Seen::Flagged(true)) => cat.flagged_expected += 1,
        (Expect::Either, Seen::Flagged(true)) => cat.flagged_allowed += 1,
        (Expect::MustFlag, Seen::Absent) => {
            if absent_ok {
                cat.flagged_expected += 1;
            } else {
                wrong(cat, "missing with no report");
            }
        }
        (Expect::Either, Seen::Absent) => {
            if absent_ok {
                cat.flagged_allowed += 1;
            } else {
                wrong(cat, "missing with no report");
            }
        }
    }
}

/// Score one plan against the truth.
pub fn score(truth: &Truth, plan: &ImportPlan, rep: &MoveReport) -> Score {
    let mut s = Score::default();
    let tenant = &plan.tenant;
    let r = &rep.reconciliation;
    if !r.all_balanced {
        s.unbalanced += 1;
        s.notes.push("reconciliation does not balance".into());
    }
    if truth.incomplete && plan.complete {
        s.completeness_wrong += 1;
        s.notes
            .push("export incomplete but plan says complete".into());
    }
    let refs: HashSet<&str> = rep
        .entries
        .iter()
        .filter_map(|e| e.source_ref.as_deref())
        .collect();
    let people_absent_ok = r.all_balanced
        && rep
            .by_outcome
            .iter()
            .any(|(k, v)| (k == "not_moved" || k == "needs_human") && *v > 0);

    // Videos.
    let vids: HashMap<&str, &crate::model::PlanVideo> = plan
        .videos
        .iter()
        .map(|v| (v.source_id.as_str(), v))
        .collect();
    let truth_vids: HashSet<String> = truth.videos.iter().map(|v| v.id.to_string()).collect();
    for tv in &truth.videos {
        let id = tv.id.to_string();
        let seen = match vids.get(id.as_str()) {
            None => Seen::Absent,
            Some(pv) => {
                let eq = pv.title == tv.title
                    && pv.description == tv.description
                    && pv.duration_seconds == tv.duration
                    && (pv.access == "free") == tv.free
                    && pv.source_file.as_ref().map(|f| f.url.clone()) == tv.source_url;
                if pv.needs_human.is_empty() {
                    Seen::Clean(eq)
                } else {
                    let ok = (pv.title.is_none()
                        || pv.title == tv.title
                        || tv.expect != Expect::Exact)
                        && (pv.duration_seconds.is_none() || pv.duration_seconds == tv.duration);
                    Seen::Flagged(ok)
                }
            }
        };
        let absent_ok = !plan.complete || refs.contains(id.as_str());
        judge(
            &mut s.videos,
            &mut s.notes,
            &format!("video {id}"),
            tv.expect,
            seen,
            absent_ok,
        );
    }
    for pv in &plan.videos {
        if !truth_vids.contains(&pv.source_id) && pv.needs_human.is_empty() {
            s.videos.wrong += 1;
            s.notes.push(format!(
                "video {} is in the plan but not in the truth",
                pv.source_id
            ));
        }
        if !pv.needs_human.is_empty() && !refs.contains(pv.source_id.as_str()) {
            s.unreported_flags += 1;
        }
    }
    // Collections.
    for tc in &truth.collections {
        let id = tc.id.to_string();
        let seen = match plan.collections.iter().find(|c| c.source_id == id) {
            None => Seen::Absent,
            Some(pc) => {
                let got: Vec<(bool, String)> = pc
                    .items
                    .iter()
                    .map(|i| (i.kind == "video", i.source_id.clone()))
                    .collect();
                let want: Vec<(bool, String)> =
                    tc.items.iter().map(|(v, i)| (*v, i.to_string())).collect();
                let positions_ok = pc
                    .items
                    .iter()
                    .enumerate()
                    .all(|(i, it)| it.position as usize == i + 1);
                if pc.needs_human.is_empty() {
                    Seen::Clean(got == want && positions_ok)
                } else {
                    if !refs.contains(id.as_str()) {
                        s.unreported_flags += 1;
                    }
                    Seen::Flagged(true)
                }
            }
        };
        judge(
            &mut s.collections,
            &mut s.notes,
            &format!("collection {id}"),
            tc.expect,
            seen,
            false,
        );
    }
    // Prices.
    for tp in &truth.prices {
        let pid = stable_id(
            "pln",
            tenant,
            "plan",
            &format!("{}/{}", tp.product, tp.interval),
        );
        let seen = match plan.plans.iter().find(|p| p.id == pid) {
            None => Seen::Absent,
            Some(pp) => {
                let eq =
                    pp.price_cents == Some(tp.cents) && pp.currency.as_deref() == Some(tp.currency);
                if pp.needs_human.is_empty() {
                    Seen::Clean(eq)
                } else {
                    Seen::Flagged(pp.price_cents.is_none() || eq)
                }
            }
        };
        let product_flagged = plan
            .products
            .iter()
            .any(|p| p.source_id == tp.product.to_string() && !p.needs_human.is_empty());
        judge(
            &mut s.prices,
            &mut s.notes,
            &format!("price {}/{}", tp.product, tp.interval),
            tp.expect,
            seen,
            product_flagged,
        );
    }
    // Members.
    let members: HashMap<&str, &crate::model::PlanMember> =
        plan.members.iter().map(|m| (m.email.as_str(), m)).collect();
    let truth_members: HashSet<&str> = truth.members.iter().map(|m| m.email.as_str()).collect();
    for tm in &truth.members {
        let seen = match members.get(tm.email.as_str()) {
            None => Seen::Absent,
            Some(pm) => {
                let first = pm.first_name.clone().unwrap_or_default();
                let last = pm.last_name.clone().unwrap_or_default();
                if pm.needs_human.is_empty() {
                    Seen::Clean(
                        first == tm.first && last == tm.last && pm.marketing_opt_in == tm.opt_in,
                    )
                } else {
                    Seen::Flagged(
                        (first.is_empty() || first == tm.first)
                            && (last.is_empty() || last == tm.last),
                    )
                }
            }
        };
        judge(
            &mut s.members,
            &mut s.notes,
            &format!("member {}", tm.email),
            tm.expect,
            seen,
            people_absent_ok,
        );
    }
    for pm in &plan.members {
        if !truth_members.contains(pm.email.as_str()) && pm.needs_human.is_empty() {
            s.members.wrong += 1;
            s.notes.push(format!(
                "member {} is in the plan but not in the truth",
                pm.email
            ));
        }
        if !pm.needs_human.is_empty() && !refs.contains(pm.email.as_str()) {
            s.unreported_flags += 1;
        }
    }
    // Subscriptions, rentals, purchases.
    let mut subs: HashMap<(&str, &str), &crate::model::PlanSubscription> = HashMap::new();
    for ps in &plan.subscriptions {
        if let Some(p) = &ps.source_product_id {
            subs.insert((ps.member_email.as_str(), p.as_str()), ps);
        }
        if !ps.needs_human.is_empty() && !refs.contains(ps.member_email.as_str()) {
            s.unreported_flags += 1;
        }
    }
    let mut purs: HashMap<(&str, &str, &str), &crate::model::PlanPurchase> = HashMap::new();
    for pp in &plan.purchases {
        if let Some(p) = &pp.source_product_id {
            purs.insert((pp.member_email.as_str(), p.as_str(), pp.kind.as_str()), pp);
        }
        if !pp.needs_human.is_empty() && !refs.contains(pp.member_email.as_str()) {
            s.unreported_flags += 1;
        }
    }
    let mut truth_sub_keys: HashSet<(String, String)> = HashSet::new();
    let mut truth_pur_keys: HashSet<(String, String, &str)> = HashSet::new();
    for ts in &truth.subs {
        let product = ts.product.to_string();
        let date = ts.date.map(fmt_utc);
        let what = format!("{} {} {}", ts.kind, ts.email, product);
        if ts.kind == "subscription" {
            truth_sub_keys.insert((ts.email.clone(), product.clone()));
            let renewal = if matches!(ts.status, "active" | "trialing") {
                date.clone()
            } else {
                None
            };
            let seen = match subs.get(&(ts.email.as_str(), product.as_str())) {
                None => Seen::Absent,
                Some(ps) => {
                    let plan_ok = match ts.interval {
                        "month" | "year" => {
                            ps.plan_id.as_deref()
                                == Some(
                                    stable_id(
                                        "pln",
                                        tenant,
                                        "plan",
                                        &format!("{product}/{}", ts.interval),
                                    )
                                    .as_str(),
                                )
                        }
                        _ => ps.plan_id.is_none(),
                    };
                    let eq = ps.status == ts.status
                        && ps.next_renewal_at == renewal
                        && ps.access_until == date
                        && ps.interval.as_deref() == Some(ts.interval)
                        && ps.billing_platform == ts.billing
                        && ps.provider_customer_id == ts.provider
                        && ps.coupon == ts.coupon
                        && ps.billing_movable == (ts.billing == "stripe" && ts.provider.is_some())
                        && plan_ok;
                    if ps.needs_human.is_empty() {
                        Seen::Clean(eq)
                    } else {
                        Seen::Flagged(
                            (ps.next_renewal_at.is_none() || ps.next_renewal_at == renewal)
                                && (ps.access_until.is_none() || ps.access_until == date),
                        )
                    }
                }
            };
            judge(
                &mut s.renewals,
                &mut s.notes,
                &what,
                ts.expect,
                seen,
                people_absent_ok,
            );
        } else {
            truth_pur_keys.insert((ts.email.clone(), product.clone(), ts.kind));
            let seen = match purs.get(&(ts.email.as_str(), product.as_str(), ts.kind)) {
                None => Seen::Absent,
                Some(pp) => {
                    let eq = pp.expires_at == date && pp.coupon == ts.coupon;
                    if pp.needs_human.is_empty() {
                        Seen::Clean(eq)
                    } else {
                        Seen::Flagged(pp.expires_at.is_none() || pp.expires_at == date)
                    }
                }
            };
            let cat = if ts.kind == "rental" {
                &mut s.renewals
            } else {
                &mut s.purchases
            };
            judge(cat, &mut s.notes, &what, ts.expect, seen, people_absent_ok);
        }
    }
    for ps in &plan.subscriptions {
        let known = ps
            .source_product_id
            .as_ref()
            .is_some_and(|p| truth_sub_keys.contains(&(ps.member_email.clone(), p.clone())));
        if !known && ps.needs_human.is_empty() {
            s.renewals.wrong += 1;
            s.notes.push(format!(
                "subscription {} {:?} is in the plan but not in the truth",
                ps.member_email, ps.source_product_id
            ));
        }
    }
    for pp in &plan.purchases {
        let kind: &str = if pp.kind == "rental" {
            "rental"
        } else {
            "purchase"
        };
        let known = pp
            .source_product_id
            .as_ref()
            .is_some_and(|p| truth_pur_keys.contains(&(pp.member_email.clone(), p.clone(), kind)));
        if !known && pp.needs_human.is_empty() {
            s.purchases.wrong += 1;
            s.notes.push(format!(
                "purchase {} {:?} is in the plan but not in the truth",
                pp.member_email, pp.source_product_id
            ));
        }
    }
    s
}
