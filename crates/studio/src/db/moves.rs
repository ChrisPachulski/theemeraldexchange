//! Bringing an export's plan (`studio_mover::ImportPlan`) into a tenant.
//!
//! [`TenantDb::move_settle`] does all of it: the first pass, a newer export,
//! and a decision made by hand later. It loads what is there, works out what
//! should be there, and (unless it is only a preview) writes the difference in
//! one transaction. A preview is the same computation without the writing.
//!
//! Three rules:
//! * Nothing uncertain is made live. It is `held`, with the reason, until a
//!   person decides. A held subscription that was already set up to renew is
//!   stopped from charging; access already paid for stays.
//! * Nothing changed here is overwritten. `written` remembers what the last
//!   pass wrote; a value that differs from it now was changed by somebody.
//! * Nothing charges: the engine runs with a provider that refuses
//!   everything, and nothing that is due is run. Until the owner says an
//!   export is the final one, the old platform goes on charging, so imported
//!   subscriptions are held in the engine and never come due here.

use super::billing::{Link, PlanSpec, Refuse, SELF, Want, Work, import_stop_key, json, plan_spec};
use super::tenant::{Plan, TenantDb, clean_tag};
use super::{DbError, DbResult};
use crate::ids::{new_id, now};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};
use std::collections::{BTreeMap, HashMap, HashSet};
use studio_billing::{
    CancelMode, CouponDuration, CouponId, CouponKind, Currency, ImportOptions, NewCoupon,
    SubscriptionId, Timestamp,
};
use studio_mover::ImportPlan;
use studio_mover::dates::parse_utc;
use studio_mover::model::*;

/// "For good" in `rentals.until`: 9999-12-31.
pub const FOREVER: i64 = 253_402_214_400;

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveKind {
    Product,
    Plan,
    Video,
    Collection,
    Member,
    Subscription,
    Purchase,
}
use MoveKind as K;

impl MoveKind {
    pub const ALL: [MoveKind; 7] = [
        K::Product,
        K::Plan,
        K::Video,
        K::Collection,
        K::Member,
        K::Subscription,
        K::Purchase,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            K::Product => "product",
            K::Plan => "plan",
            K::Video => "video",
            K::Collection => "collection",
            K::Member => "member",
            K::Subscription => "subscription",
            K::Purchase => "purchase",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MoveState {
    Live,
    Held,
    Dismissed,
}

impl MoveState {
    fn as_str(self) -> &'static str {
        match self {
            MoveState::Live => "live",
            MoveState::Held => "held",
            MoveState::Dismissed => "dismissed",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "live" => MoveState::Live,
            "dismissed" => MoveState::Dismissed,
            _ => MoveState::Held,
        }
    }
}

/// What a person decided about one held thing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Fix {
    /// Leave it out for good.
    Dismiss,
    /// It is right as exported. A missing name can be given.
    Accept {
        #[serde(default)]
        title: Option<String>,
    },
    /// Charge and renew here from this instant on.
    Renew {
        at: i64,
        /// One of this server's plans, when the export does not say which.
        #[serde(default)]
        plan_id: Option<String>,
    },
    /// Access until this instant (`null`: no end), never charged.
    Access { at: Option<i64> },
}

/// What one coupon code is worth. Both empty: no discount from now on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouponTerm {
    #[serde(default)]
    pub percent_bps: Option<i64>,
    #[serde(default)]
    pub amount_cents: Option<i64>,
    /// The next payment only; otherwise every payment.
    #[serde(default)]
    pub once: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceTerm {
    pub cents: i64,
    pub currency: String,
}

/// What the export cannot say and one answer settles for everybody.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decisions {
    /// By the mover's plan id.
    #[serde(default)]
    pub prices: BTreeMap<String, PriceTerm>,
    /// By code.
    #[serde(default)]
    pub coupons: BTreeMap<String, CouponTerm>,
    /// By the mover's product id: the mover's ids of the titles a one-off
    /// purchase or rental of it covers.
    #[serde(default)]
    pub titles: BTreeMap<String, Vec<String>>,
}

impl Decisions {
    pub fn check(&self) -> Result<(), &'static str> {
        for p in self.prices.values() {
            let c = Currency::from_code(&p.currency).ok_or("currency")?;
            if !(c.minimum_charge()..=100_000_000).contains(&p.cents) {
                return Err("price_cents");
            }
        }
        for c in self.coupons.values() {
            let ok = match (c.percent_bps, c.amount_cents) {
                (Some(_), Some(_)) => false,
                (Some(p), None) => (1..=10_000).contains(&p),
                (None, Some(a)) => (1..=100_000_000).contains(&a),
                (None, None) => true,
            };
            if !ok {
                return Err("coupons");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
enum Doc {
    Product(PlanProduct),
    Plan(PlanPlan),
    Video(PlanVideo),
    Collection(PlanCollection),
    Member(PlanMember),
    Subscription(PlanSubscription),
    Purchase(PlanPurchase),
}

macro_rules! each_doc {
    ($d:expr, $x:ident => $e:expr) => {
        match $d {
            Doc::Product($x) => $e,
            Doc::Plan($x) => $e,
            Doc::Video($x) => $e,
            Doc::Collection($x) => $e,
            Doc::Member($x) => $e,
            Doc::Subscription($x) => $e,
            Doc::Purchase($x) => $e,
        }
    };
}

impl Doc {
    fn parse(kind: MoveKind, s: &str) -> Result<Doc, serde_json::Error> {
        Ok(match kind {
            K::Product => Doc::Product(serde_json::from_str(s)?),
            K::Plan => Doc::Plan(serde_json::from_str(s)?),
            K::Video => Doc::Video(serde_json::from_str(s)?),
            K::Collection => Doc::Collection(serde_json::from_str(s)?),
            K::Member => Doc::Member(serde_json::from_str(s)?),
            K::Subscription => Doc::Subscription(serde_json::from_str(s)?),
            K::Purchase => Doc::Purchase(serde_json::from_str(s)?),
        })
    }
    fn text(&self) -> String {
        each_doc!(self, x => serde_json::to_string(x)).unwrap_or_default()
    }
    fn flags(&self) -> &[String] {
        each_doc!(self, x => &x.needs_human)
    }
    fn owner(&self) -> Option<&str> {
        match self {
            Doc::Member(m) => Some(&m.id),
            Doc::Subscription(s) => Some(&s.member_id),
            Doc::Purchase(p) => Some(&p.member_id),
            _ => None,
        }
    }
    /// Recognises the same thing under another id: the mover derives ids from
    /// the customer id when there is a usable one, else from the address.
    fn natural(&self) -> Option<String> {
        let p = |x: &Option<String>| x.clone().unwrap_or_default();
        match self {
            Doc::Member(m) => Some(m.email.clone()),
            Doc::Subscription(s) => Some(format!("{}|{}", s.member_email, p(&s.source_product_id))),
            Doc::Purchase(x) => Some(format!(
                "{}|{}|{}",
                x.member_email,
                p(&x.source_product_id),
                x.kind
            )),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
struct Item {
    id: String,
    doc: Doc,
    state: MoveState,
    why: Vec<String>,
    notes: Vec<String>,
    written: Value,
    server_id: Option<String>,
    fix: Option<Fix>,
    absent: bool,
    /// As it is stored, to write only what changed. `None`: new.
    stored: Option<String>,
    fresh: bool,
}

impl Item {
    fn row(&self, kind: MoveKind) -> Value {
        json!([
            kind.as_str(),
            self.id,
            self.doc.owner(),
            self.state.as_str(),
            serde_json::to_string(&self.why).unwrap_or_default(),
            serde_json::to_string(&self.notes).unwrap_or_default(),
            self.doc.text(),
            self.written.to_string(),
            self.server_id,
            self.fix
                .as_ref()
                .and_then(|f| serde_json::to_string(f).ok()),
            i64::from(self.absent),
        ])
    }
    fn accepted(&self) -> bool {
        matches!(self.fix, Some(Fix::Accept { .. }))
    }
    fn given_title(&self) -> Option<&str> {
        match &self.fix {
            Some(Fix::Accept { title: Some(t) }) if !t.trim().is_empty() => Some(t),
            _ => None,
        }
    }
    fn hold(&mut self, why: Vec<String>) {
        self.state = MoveState::Held;
        self.why = why;
    }
    fn live(&mut self) {
        self.state = MoveState::Live;
        self.why.clear();
    }
    fn dismissed(&self) -> bool {
        self.fix == Some(Fix::Dismiss)
    }
}

/// One line of text as the server stores it: control characters become
/// spaces (dropping them would run two words together).
fn clean(s: &str, max: usize, lines: bool) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() && !(lines && c == '\n') {
                ' '
            } else {
                c
            }
        })
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

/// How often each thing happened, by kind.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct KindCount {
    pub total: u64,
    pub created: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub live: u64,
    pub held: u64,
    pub dismissed: u64,
    pub absent: u64,
}

/// What a pass did, or would do.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MoveResult {
    pub counts: BTreeMap<String, KindCount>,
    /// Subscriptions that renew here from their date on.
    pub renew_here: u64,
    /// Of those, members whose card could be copied by the payment provider.
    pub cards_could_move: u64,
    /// Of those, members with no card here yet.
    pub cards_needed: u64,
    /// Access to a date (or without end) that is never charged here.
    pub access_only: u64,
    /// Of those, app-store subscribers.
    pub app_store: u64,
    /// Held things by reason.
    pub held_by_reason: BTreeMap<String, u64>,
    /// Values that were changed here since the last pass and were kept.
    pub kept: Vec<String>,
    pub kept_total: u64,
    /// In an earlier export, not in this one.
    pub absent_members: Vec<String>,
    /// What the server has no place for: what, how many.
    pub not_represented: BTreeMap<String, u64>,
    /// Asked of the owner: plans without a usable price, coupon codes, one-off
    /// products.
    pub questions: Vec<Value>,
    /// A few subscriptions with their dates, for the owner to compare.
    pub samples: Vec<Value>,
}

const LIST_MAX: usize = 200;

impl MoveResult {
    fn count(&mut self, k: MoveKind) -> &mut KindCount {
        self.counts.entry(k.as_str().into()).or_default()
    }
    fn keep(&mut self, what: String) {
        self.kept_total += 1;
        if self.kept.len() < LIST_MAX {
            self.kept.push(what);
        }
    }
    fn missing(&mut self, what: &str, n: u64) {
        if n > 0 {
            *self.not_represented.entry(what.into()).or_default() += n;
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct MoveSettings {
    pub decisions: Decisions,
    pub cut_over: bool,
    #[serde(skip)]
    pub currency: Option<String>,
}

/// How much of the tenant to look at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    All,
    /// One member's things (and the catalogue).
    Owner(String),
}

#[derive(Clone, Debug)]
struct VideoRow {
    title: String,
    description: String,
    access: String,
    state: String,
    publish_at: Option<i64>,
    ready: bool,
    tags: Vec<String>,
}

#[derive(Clone, Debug)]
struct CollectionRow {
    title: String,
    description: String,
    kind: String,
    items: Vec<String>,
}

#[derive(Default)]
struct Server {
    plans: HashMap<String, Plan>,
    videos: HashMap<String, VideoRow>,
    collections: HashMap<String, CollectionRow>,
    /// id -> (email, name)
    users: HashMap<String, (String, String)>,
    by_email: HashMap<String, String>,
    rentals: HashMap<(String, String), i64>,
    offers: HashMap<(String, String), i64>,
}

/// Everything to write, as rows for bulk statements.
#[derive(Default)]
struct Writes {
    plans: Vec<Value>,
    videos: Vec<Value>,
    tags: Vec<(String, Vec<String>)>,
    collections: Vec<Value>,
    collection_items: Vec<(String, Vec<String>)>,
    new_users: Vec<Value>,
    users: Vec<(String, String, String)>,
    subs: Vec<Value>,
    rentals: Vec<Value>,
    offers: Vec<Value>,
    items: Vec<Value>,
    gone_items: Vec<(&'static str, String)>,
}

/// A plan of the export on this server.
#[derive(Clone, Debug)]
struct Priced {
    spec: PlanSpec,
    /// What its members pay on the old platform. The plan's price here may
    /// have been changed since.
    paying: i64,
}

/// Where a subscription should stand.
enum Target {
    /// Renews here.
    Renew {
        plan: Priced,
        at: i64,
        coupon: Option<(String, CouponTerm)>,
    },
    /// Access only. `why`: also show it to a person.
    Access {
        until: Option<i64>,
        why: Vec<String>,
    },
    /// Nothing any more (expired, refunded): recorded with its date.
    Over {
        at: Option<i64>,
    },
    Hold(Vec<String>),
}

struct Settle {
    now: i64,
    at: i64,
    decisions: Decisions,
    /// Renewals are charged here (the final export has been applied, or is
    /// being applied now).
    cut_over: bool,
    items: BTreeMap<MoveKind, BTreeMap<String, Item>>,
    server: Server,
    work: Work,
    writes: Writes,
    out: MoveResult,
    /// Plan item id -> what it is on this server, or why it is not.
    plans: HashMap<String, Result<Priced, Vec<String>>>,
    currency: Option<Currency>,
    /// The plan row access without a plan of its own hangs on.
    access_plan: Option<String>,
    config: Box<dyn Fn(Currency) -> studio_billing::TenantConfig + Send>,
}

/// A new value from the export for a field that may have been changed here:
/// take it only if what is here is what the last pass wrote.
fn take(
    out: &mut MoveResult,
    what: impl Fn() -> String,
    written: &mut Value,
    field: &str,
    here: &Value,
    new: Value,
) -> Option<Value> {
    let mine = written.get(field);
    if *here == new {
        written[field] = new;
        return None;
    }
    if mine == Some(here) {
        written[field] = new.clone();
        return Some(new);
    }
    // Changed here. Worth a line only if the export also says something new.
    if mine != Some(&new) {
        out.keep(what());
    }
    None
}

impl Settle {
    fn item(&self, k: MoveKind, id: &str) -> Option<&Item> {
        self.items.get(&k)?.get(id)
    }

    /// The server's id of a live thing that still exists there.
    fn server_video(&self, item: &str) -> Option<String> {
        let i = self.item(K::Video, item)?;
        i.server_id
            .clone()
            .filter(|id| i.state == MoveState::Live && self.server.videos.contains_key(id))
    }

    fn each(&mut self, k: MoveKind, mut f: impl FnMut(&mut Self, &mut Item)) {
        let mut items = self.items.remove(&k).unwrap_or_default();
        for i in items.values_mut() {
            if i.dismissed() {
                i.state = MoveState::Dismissed;
                i.why.clear();
            } else {
                f(self, i);
            }
        }
        self.items.insert(k, items);
    }

    fn currency(&mut self) -> Option<Currency> {
        if self.currency.is_some() {
            return self.currency;
        }
        // The account's, else what is already priced here, else the currency
        // most of the moved subscriptions are in.
        let open = self
            .work
            .engine
            .currency(SELF)
            .ok()
            .filter(|_| self.work.open);
        let mut rows: Vec<&Plan> = self
            .server
            .plans
            .values()
            .filter(|p| p.active && p.price_cents > 0)
            .collect();
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        let here = rows.first().and_then(|p| Currency::from_code(&p.currency));
        let mut n: BTreeMap<Currency, u64> = BTreeMap::new();
        for i in self
            .items
            .get(&K::Subscription)
            .into_iter()
            .flat_map(|m| m.values())
        {
            if let Doc::Subscription(x) = &i.doc
                && let Some(p) = x.plan_id.as_deref().and_then(|p| self.item(K::Plan, p))
                && let Doc::Plan(p) = &p.doc
                && let Some(c) = p.currency.as_deref().and_then(Currency::from_code)
            {
                *n.entry(c).or_default() += 1;
            }
        }
        for i in self
            .items
            .get(&K::Plan)
            .into_iter()
            .flat_map(|m| m.values())
        {
            if let Doc::Plan(p) = &i.doc
                && let Some(c) = p.currency.as_deref().and_then(Currency::from_code)
            {
                n.entry(c).or_default();
            }
        }
        let most = n.iter().max_by_key(|(_, n)| **n).map(|(c, _)| *c);
        self.currency = open.or(here).or(most);
        self.currency
    }

    fn products(&mut self) {
        let priced: HashSet<String> = self
            .items
            .get(&K::Plan)
            .into_iter()
            .flat_map(|m| m.values())
            .filter(|i| self.decisions.prices.contains_key(&i.id))
            .filter_map(|i| match &i.doc {
                Doc::Plan(p) => Some(p.product_id.clone()),
                _ => None,
            })
            .collect();
        self.each(K::Product, |me, i| {
            let mut why = i.doc.flags().to_vec();
            if priced.contains(&i.id) {
                why.retain(|w| !w.contains("price"));
            }
            let Doc::Product(p) = &i.doc else { return };
            if p.name.is_none() && i.given_title().is_none() {
                why.push("no_name".into());
            }
            me.out
                .missing("product descriptions", u64::from(p.description.is_some()));
            why.dedup();
            if why.is_empty() || i.accepted() && (p.name.is_some() || i.given_title().is_some()) {
                i.live();
            } else {
                i.hold(why);
            }
        });
    }

    fn plan_rows(&mut self) {
        // "Pass" if a product is sold one way, "Pass (yearly)" if both.
        let mut ways: HashMap<String, HashSet<String>> = HashMap::new();
        for i in self
            .items
            .get(&K::Plan)
            .into_iter()
            .flat_map(|m| m.values())
        {
            if let Doc::Plan(p) = &i.doc
                && matches!(p.interval.as_str(), "month" | "year")
            {
                ways.entry(p.product_id.clone())
                    .or_default()
                    .insert(p.interval.clone());
            }
        }
        let bills_in = self.currency();
        self.each(K::Plan, |me, i| {
            let Doc::Plan(p) = i.doc.clone() else { return };
            let product = me.item(K::Product, &p.product_id).cloned();
            let (name, active) = match &product {
                Some(Item {
                    doc: Doc::Product(x),
                    ..
                }) => (
                    product
                        .as_ref()
                        .and_then(|i| i.given_title())
                        .map(str::to_string)
                        .or(x.name.clone()),
                    x.active == Some(true),
                ),
                _ => (None, false),
            };
            if matches!(p.interval.as_str(), "purchase" | "rental") {
                me.one_off_price(i, &p);
                return;
            }
            let given = me.decisions.prices.get(&i.id);
            let mut why = Vec::new();
            if given.is_none() && product.as_ref().is_some_and(|i| i.state != MoveState::Live) {
                why.push("product_held".into());
            }
            let price = match (given, p.price_cents, p.currency.as_deref()) {
                (Some(g), _, _) => Some((g.cents, g.currency.to_ascii_uppercase())),
                (None, Some(c), Some(cur)) if p.needs_human.is_empty() => {
                    Some((c, cur.to_ascii_uppercase()))
                }
                _ => None,
            };
            if price.is_none() {
                why.extend(p.needs_human.clone());
                if p.needs_human.is_empty() {
                    why.push("price_unknown".to_string());
                }
                me.out.questions.push(json!({
                    "ask": "price", "plan": i.id, "name": name, "interval": p.interval,
                    "currency": p.currency,
                }));
            }
            let Some(name) = name else {
                why.push("no_name".into());
                me.plans.insert(i.id.clone(), Err(vec!["plan_held".into()]));
                i.hold(why);
                return;
            };
            if let Some((cents, cur)) = &price {
                match Currency::from_code(cur) {
                    None => why.push("currency_not_billed".into()),
                    c if c != bills_in => why.push("another_currency".into()),
                    Some(_) if *cents <= 0 => why.push("price_unknown".into()),
                    Some(_) => {}
                }
            }
            let (Some((cents, cur)), true) = (price, why.is_empty()) else {
                me.plans.insert(i.id.clone(), Err(vec!["plan_held".into()]));
                i.hold(why);
                return;
            };
            let both = ways.get(&p.product_id).is_some_and(|w| w.len() > 1);
            let mut name = clean(&name, 60, false);
            if both {
                name.push_str(if p.interval == "year" {
                    " (yearly)"
                } else {
                    " (monthly)"
                });
            }
            let trial = i64::from(p.trial_days.unwrap_or(0));
            let mut repriced = false;
            let row = i
                .server_id
                .as_ref()
                .and_then(|id| me.server.plans.get(id))
                .cloned();
            let row = match row {
                Some(mut row) => {
                    let label = row.name.clone();
                    let w = &mut i.written;
                    let mut changed = false;
                    if let Some(v) = take(
                        &mut me.out,
                        || format!("plan {label}: name"),
                        w,
                        "name",
                        &json!(row.name),
                        json!(name),
                    ) {
                        row.name = v.as_str().unwrap_or_default().into();
                        changed = true;
                    }
                    if let Some(v) = take(
                        &mut me.out,
                        || format!("plan {label}: price"),
                        w,
                        "price",
                        &json!(row.price_cents),
                        json!(cents),
                    ) {
                        row.price_cents = v.as_i64().unwrap_or(cents);
                        repriced = true;
                        changed = true;
                    }
                    if let Some(v) = take(
                        &mut me.out,
                        || format!("plan {label}: trial"),
                        w,
                        "trial",
                        &json!(row.trial_days),
                        json!(trial),
                    ) {
                        row.trial_days = v.as_i64().unwrap_or(0);
                        changed = true;
                    }
                    if let Some(v) = take(
                        &mut me.out,
                        || format!("plan {label}: on sale"),
                        w,
                        "active",
                        &json!(row.active),
                        json!(active),
                    ) {
                        row.active = v.as_bool().unwrap_or(false);
                        changed = true;
                    }
                    if changed {
                        me.write_plan(&row, &i.id);
                    }
                    row
                }
                None => {
                    let row = Plan {
                        id: new_id("p"),
                        name: name.clone(),
                        price_cents: cents,
                        currency: cur,
                        interval: p.interval.clone(),
                        active,
                        trial_days: trial,
                    };
                    i.written =
                        json!({"name": name, "price": cents, "trial": trial, "active": active});
                    i.server_id = Some(row.id.clone());
                    me.write_plan(&row, &i.id);
                    row
                }
            };
            i.live();
            let spec = plan_spec(&row).map_err(|_| vec!["plan_held".to_string()]);
            if let Ok(spec) = &spec
                && repriced
                && me.work.link(Link::Plan, &row.id).is_some()
            {
                // For new members and for imports still waiting; nobody who
                // already pays here is given another price by an import.
                let _ = me.work.price_plan(spec, false);
            }
            me.plans.insert(
                i.id.clone(),
                spec.map(|spec| Priced {
                    spec,
                    paying: cents,
                }),
            );
            me.server.plans.insert(row.id.clone(), row);
        });
    }

    fn write_plan(&mut self, r: &Plan, source: &str) {
        self.writes.plans.push(json!([
            r.id,
            source,
            r.name,
            r.price_cents,
            r.currency,
            r.interval,
            i64::from(r.active),
            r.trial_days,
            self.now
        ]));
    }

    /// The price of buying or renting a product: an offer, if the product is
    /// one title here.
    fn one_off_price(&mut self, i: &mut Item, p: &PlanPlan) {
        if p.interval == "rental" {
            // The export has a price but not how long a rental lasts.
            i.hold(vec!["rental_length_unknown".into()]);
            return;
        }
        let titles = self.decisions.titles.get(&p.product_id).cloned();
        let one = match titles.as_deref() {
            Some([one]) => self.server_video(one),
            _ => None,
        };
        let price = p
            .price_cents
            .filter(|_| p.needs_human.is_empty())
            .zip(p.currency.as_deref().and_then(Currency::from_code));
        let bills_in = self.currency();
        let why = match (&titles, &one, price) {
            (None, ..) => "titles_unknown",
            (_, _, None) => "price_unknown",
            (_, _, Some((_, c))) if Some(c) != bills_in => "another_currency",
            (Some(t), ..) if t.len() != 1 => "several_titles_one_price",
            (_, None, _) => "title_held",
            (_, Some(video), Some((cents, c))) => {
                let key = (video.clone(), "buy".to_string());
                let here = json!(self.server.offers.get(&key));
                let fresh = i.written.get("price").is_none() && here.is_null();
                let new = if fresh {
                    i.written = json!({ "price": cents });
                    Some(json!(cents))
                } else {
                    take(
                        &mut self.out,
                        || "purchase price of a title".into(),
                        &mut i.written,
                        "price",
                        &here,
                        json!(cents),
                    )
                };
                if new.is_some() {
                    self.writes.offers.push(json!([
                        video,
                        cents,
                        c.code().to_ascii_uppercase(),
                        self.now
                    ]));
                    self.server.offers.insert(key, cents);
                }
                i.server_id = Some(video.clone());
                i.live();
                return;
            }
        };
        i.hold(vec![why.into()]);
    }

    fn videos(&mut self) {
        self.each(K::Video, |me, i| {
            let Doc::Video(v) = i.doc.clone() else { return };
            let o = &mut me.out;
            o.missing("video file addresses (kept here for fetching)", u64::from(v.source_file.is_some() || v.files_api_url.is_some()));
            o.missing("video thumbnails", u64::from(v.thumbnail_url.is_some()));
            o.missing("video series, season or episode numbers", u64::from(v.series_name.is_some() || v.season_number.is_some() || v.episode_number.is_some()));
            o.missing("video creation dates", u64::from(v.source_created_at.is_some()));
            let title = i
                .given_title()
                .map(str::to_string)
                .or(v.title.clone())
                .map(|t| clean(&t, 200, false))
                .filter(|t| !t.is_empty());
            let gone = i
                .server_id
                .as_ref()
                .is_some_and(|id| !me.server.videos.contains_key(id));
            if gone {
                // Deleted here after an earlier pass.
                me.out.keep(format!("video {}: deleted here", title.unwrap_or_default()));
                i.live();
                return;
            }
            if i.server_id.is_none() && !(v.needs_human.is_empty() || i.accepted()) {
                i.hold(v.needs_human.clone());
                return;
            }
            let Some(title) = title else {
                i.hold(vec!["no_title".into()]);
                return;
            };
            let description = clean(v.description.as_deref().unwrap_or(""), 5000, true);
            let access = if v.access == "free" { "free" } else { "paid" };
            let mut tags: Vec<String> = v.tags.iter().filter_map(|t| clean_tag(t)).take(20).collect();
            tags.sort();
            tags.dedup();
            let id = match &i.server_id {
                Some(id) => id.clone(),
                None => new_id("v"),
            };
            let old = me.server.videos.get(&id).cloned();
            let ready = old.as_ref().is_some_and(|r| r.ready);
            // Without its file a video is a draft, whatever it was there.
            let (state, publish_at) = match v.publish_state.as_str() {
                "published" if ready => ("published", None),
                "scheduled" if ready => (
                    "published",
                    v.scheduled_at.as_deref().and_then(parse_utc),
                ),
                _ => ("draft", None),
            };
            let row = match old {
                None => {
                    i.written = json!({"title": title, "description": description, "access": access, "tags": tags, "state": state, "publish_at": publish_at});
                    me.writes.tags.push((id.clone(), tags.clone()));
                    VideoRow {
                        title,
                        description,
                        access: access.into(),
                        state: state.into(),
                        publish_at,
                        ready,
                        tags,
                    }
                }
                Some(mut r) => {
                    let before = format!("{r:?}");
                    let label = r.title.clone();
                    let w = &mut i.written;
                    let o = &mut me.out;
                    if let Some(x) = take(o, || format!("video {label}: title"), w, "title", &json!(r.title), json!(title)) {
                        r.title = x.as_str().unwrap_or_default().into();
                    }
                    if let Some(x) = take(o, || format!("video {label}: description"), w, "description", &json!(r.description), json!(description)) {
                        r.description = x.as_str().unwrap_or_default().into();
                    }
                    if let Some(x) = take(o, || format!("video {label}: free or paid"), w, "access", &json!(r.access), json!(access)) {
                        r.access = x.as_str().unwrap_or("paid").into();
                    }
                    if take(o, || format!("video {label}: tags"), w, "tags", &json!(r.tags), json!(tags)).is_some() {
                        r.tags = tags.clone();
                        me.writes.tags.push((id.clone(), tags));
                    }
                    if (w["state"].as_str(), w["publish_at"].as_i64()) == (Some(r.state.as_str()), r.publish_at) {
                        r.state = state.into();
                        r.publish_at = publish_at;
                        w["state"] = json!(state);
                        w["publish_at"] = json!(publish_at);
                    }
                    if format!("{r:?}") == before {
                        i.live();
                        return;
                    }
                    r
                }
            };
            me.writes.videos.push(json!([
                id, i.id, row.title, row.description, row.access, row.state, row.publish_at, me.now
            ]));
            me.server.videos.insert(id.clone(), row);
            i.server_id = Some(id);
            i.live();
        });
    }

    fn collections(&mut self) {
        let mut position = 0;
        self.each(K::Collection, |me, i| {
            position += 1;
            let Doc::Collection(c) = i.doc.clone() else { return };
            me.out.missing("season numbers of collections", u64::from(c.season_number.is_some()));
            let gone = i
                .server_id
                .as_ref()
                .is_some_and(|id| !me.server.collections.contains_key(id));
            if gone {
                me.out.keep(format!("collection {}: deleted here", c.name.unwrap_or_default()));
                i.live();
                return;
            }
            if i.server_id.is_none() && !(c.needs_human.is_empty() || i.accepted()) {
                i.hold(c.needs_human.clone());
                return;
            }
            let title = i
                .given_title()
                .map(str::to_string)
                .or(c.name.clone())
                .map(|t| clean(&t, 200, false))
                .filter(|t| !t.is_empty());
            let Some(title) = title else {
                i.hold(vec!["no_name".into()]);
                return;
            };
            let kind = if c.kind == "series" { "series" } else { "collection" };
            let description = clean(c.description.as_deref().unwrap_or(""), 5000, true);
            i.notes.clear();
            if !matches!(c.kind.as_str(), "series" | "playlist" | "category") {
                i.notes.push(format!("was_a_{}", c.kind));
            }
            let mut items = Vec::new();
            let (mut nested, mut waiting) = (0, 0);
            for x in &c.items {
                if x.kind != "video" {
                    nested += 1;
                } else if let Some(v) = me.server_video(&x.id) {
                    items.push(v);
                } else {
                    waiting += 1;
                }
            }
            if nested > 0 {
                i.notes.push(format!("holds_collections:{nested}"));
                me.out.missing("collections inside collections", nested);
            }
            if waiting > 0 {
                i.notes.push(format!("titles_waiting:{waiting}"));
            }
            let id = i.server_id.clone().unwrap_or_else(|| new_id("c"));
            match me.server.collections.get(&id).cloned() {
                None => {
                    i.written = json!({"title": title, "description": description, "kind": kind, "items": items});
                    me.writes.collections.push(json!([id, i.id, title, description, kind, position, me.now]));
                    me.writes.collection_items.push((id.clone(), items));
                }
                Some(mut r) => {
                    let label = r.title.clone();
                    let w = &mut i.written;
                    let o = &mut me.out;
                    let mut changed = false;
                    if let Some(x) = take(o, || format!("collection {label}: title"), w, "title", &json!(r.title), json!(title)) {
                        r.title = x.as_str().unwrap_or_default().into();
                        changed = true;
                    }
                    if let Some(x) = take(o, || format!("collection {label}: description"), w, "description", &json!(r.description), json!(description)) {
                        r.description = x.as_str().unwrap_or_default().into();
                        changed = true;
                    }
                    if let Some(x) = take(o, || format!("collection {label}: kind"), w, "kind", &json!(r.kind), json!(kind)) {
                        r.kind = x.as_str().unwrap_or_default().into();
                        changed = true;
                    }
                    if take(o, || format!("collection {label}: order"), w, "items", &json!(r.items), json!(items)).is_some() {
                        me.writes.collection_items.push((id.clone(), items));
                    }
                    if changed {
                        me.writes.collections.push(json!([id, i.id, r.title, r.description, r.kind, position, me.now]));
                    }
                }
            }
            i.server_id = Some(id);
            i.live();
        });
    }

    fn members(&mut self) {
        // Those already here first: an address that one of them has given up
        // in this export may belong to somebody new in it.
        let mut held_by: HashSet<String> = self
            .items
            .get(&K::Member)
            .into_iter()
            .flat_map(|m| m.values())
            .filter_map(|i| i.server_id.clone())
            .collect();
        self.each(K::Member, |me, i| {
            let Doc::Member(m) = i.doc.clone() else {
                return;
            };
            me.out
                .missing("consents to marketing email", u64::from(m.marketing_opt_in));
            me.out.missing(
                "customer ids of the old platform",
                m.source_customer_ids.len() as u64,
            );
            let Some(id) = i.server_id.clone() else {
                return;
            };
            i.live();
            let Some((e, n)) = me.server.users.get(&id).cloned() else {
                return;
            };
            let w = &mut i.written;
            let mut next = (e.clone(), n.clone());
            match super::normalize_email(&m.email) {
                None => {}
                Some(email) if me.server.by_email.get(&email).is_some_and(|t| *t != id) => {
                    me.out.keep(format!(
                        "member {e}: the new address {email} belongs to another account here"
                    ));
                }
                Some(email) => {
                    if let Some(x) = take(
                        &mut me.out,
                        || format!("member {e}: address"),
                        w,
                        "email",
                        &json!(e),
                        json!(email),
                    ) {
                        next.0 = x.as_str().unwrap_or_default().into();
                    }
                }
            }
            let name = member_name(&m);
            if !name.is_empty()
                && let Some(x) = take(
                    &mut me.out,
                    || format!("member {e}: name"),
                    w,
                    "name",
                    &json!(n),
                    json!(name),
                )
            {
                next.1 = x.as_str().unwrap_or_default().into();
            }
            if next != (e.clone(), n) {
                me.server.by_email.remove(&e);
                me.server.by_email.insert(next.0.clone(), id.clone());
                me.writes
                    .users
                    .push((id.clone(), next.0.clone(), next.1.clone()));
                me.server.users.insert(id, next);
            }
        });
        self.each(K::Member, |me, i| {
            let Doc::Member(m) = i.doc.clone() else {
                return;
            };
            if i.server_id.is_some() {
                return;
            }
            if !(m.needs_human.is_empty() || i.accepted()) {
                i.hold(m.needs_human.clone());
                return;
            }
            let Some(email) = super::normalize_email(&m.email) else {
                i.hold(vec!["address_not_accepted".into()]);
                return;
            };
            let id = match me.server.by_email.get(&email).cloned() {
                // Another member of the export: never two people in one account.
                Some(id) if held_by.contains(&id) => {
                    i.hold(vec!["address_of_another_member".into()]);
                    return;
                }
                // An account made here: theirs, untouched.
                Some(id) => id,
                None => {
                    let (id, name) = (new_id("u"), member_name(&m));
                    let created = m
                        .created_at
                        .as_deref()
                        .and_then(parse_utc)
                        .unwrap_or(me.now);
                    me.writes
                        .new_users
                        .push(json!([id, i.id, email, name, created]));
                    i.written = json!({"email": email, "name": name});
                    me.server.by_email.insert(email.clone(), id.clone());
                    me.server.users.insert(id.clone(), (email, name));
                    id
                }
            };
            held_by.insert(id.clone());
            i.server_id = Some(id);
            i.live();
        });
    }

    fn user_of(&self, member: &str) -> Result<String, Vec<String>> {
        match self.item(K::Member, member) {
            Some(m) if m.state == MoveState::Dismissed => Err(vec!["member_dismissed".into()]),
            Some(m) if m.state == MoveState::Live => m
                .server_id
                .clone()
                .ok_or_else(|| vec!["member_held".into()]),
            _ => Err(vec!["member_held".into()]),
        }
    }

    fn target(&mut self, i: &Item, x: &PlanSubscription) -> Target {
        let date = |v: &Option<String>| v.as_deref().and_then(parse_utc);
        let plan = |me: &Self| match &x.plan_id {
            Some(p) => me
                .plans
                .get(p)
                .cloned()
                .unwrap_or(Err(vec!["plan_held".into()])),
            None => Err(vec!["plan_unknown".into()]),
        };
        match &i.fix {
            Some(Fix::Access { at }) => {
                return Target::Access {
                    until: *at,
                    why: vec![],
                };
            }
            Some(Fix::Renew { at, plan_id }) => {
                let plan = match plan_id {
                    Some(id) => self
                        .server
                        .plans
                        .get(id)
                        .and_then(|p| plan_spec(p).ok())
                        .map(|spec| Priced {
                            paying: spec.price,
                            spec,
                        })
                        .ok_or_else(|| vec!["plan_held".to_string()]),
                    None => plan(self),
                };
                return match plan {
                    Err(why) => Target::Hold(why),
                    Ok(plan) => match self.coupon(x) {
                        Err(why) => Target::Hold(why),
                        Ok(coupon) => Target::Renew {
                            plan,
                            at: *at,
                            coupon,
                        },
                    },
                };
            }
            _ => {}
        }
        if !x.needs_human.is_empty() {
            return Target::Hold(x.needs_human.clone());
        }
        let until = date(&x.access_until);
        // A date that is there but cannot be read is not "no date".
        if x.access_until.is_some() && until.is_none() {
            return Target::Hold(vec!["date_unusable".into()]);
        }
        match x.status.as_str() {
            "active" | "trialing" => {
                let Some(at) = date(&x.next_renewal_at) else {
                    return Target::Hold(vec!["date_missing".into()]);
                };
                if app_store(x) {
                    return Target::Access {
                        until: Some(at),
                        why: vec![],
                    };
                }
                if x.billing_platform != "stripe" {
                    return Target::Hold(vec!["platform_unknown".into()]);
                }
                let mut why = Vec::new();
                if at <= self.at {
                    why.push("renewal_date_has_passed".into());
                }
                let plan = plan(self).map_err(|w| why.extend(w));
                let coupon = self.coupon(x).map_err(|w| why.extend(w));
                match (plan, coupon) {
                    (Ok(plan), Ok(coupon)) if why.is_empty() => Target::Renew { plan, at, coupon },
                    _ => Target::Hold(why),
                }
            }
            "canceled" => match until {
                Some(_) => Target::Access { until, why: vec![] },
                None => Target::Hold(vec!["date_missing".into()]),
            },
            "comped" => Target::Access { until, why: vec![] },
            "paused" => Target::Access {
                until: Some(until.unwrap_or(self.at)),
                why: vec!["paused".into()],
            },
            "past_due" => Target::Hold(vec!["payment_was_failing".into()]),
            "expired" | "refunded" => Target::Over { at: until },
            _ => Target::Hold(vec!["status_unknown".into()]),
        }
    }

    /// The discount a renewal needs. A code says nothing about its value.
    fn coupon(&self, x: &PlanSubscription) -> Result<Option<(String, CouponTerm)>, Vec<String>> {
        match &x.coupon {
            None => Ok(None),
            Some(code) => match self.decisions.coupons.get(code) {
                None => Err(vec!["coupon_value_unknown".into()]),
                Some(t) if t.percent_bps.is_none() && t.amount_cents.is_none() => Ok(None),
                Some(t) => Ok(Some((code.clone(), t.clone()))),
            },
        }
    }

    fn subscriptions(&mut self) {
        // One renewing subscription per member is all the engine bills. Who
        // gets it: the one already renewing here, else the first due.
        let mut items = self.items.remove(&K::Subscription).unwrap_or_default();
        let mut targets: BTreeMap<String, Target> = BTreeMap::new();
        let mut by_user: BTreeMap<String, Vec<(bool, i64, String)>> = BTreeMap::new();
        for i in items.values() {
            let Doc::Subscription(x) = i.doc.clone() else {
                continue;
            };
            if i.dismissed() {
                continue;
            }
            let t = self.target(i, &x);
            if let (Target::Renew { at, .. }, Ok(user)) = (&t, self.user_of(&x.member_id)) {
                let renewing = self.engine_sub(i).is_some_and(|s| s.is_live());
                by_user
                    .entry(user)
                    .or_default()
                    .push((!renewing, *at, i.id.clone()));
            }
            targets.insert(i.id.clone(), t);
        }
        for (user, mut list) in by_user {
            list.sort();
            // Something else already renews for this member here: a
            // subscription they took out themselves, or another imported one.
            let here = self
                .work
                .member(&user)
                .and_then(|m| self.work.engine.latest_subscription(m))
                .filter(|s| s.is_live())
                .map(|s| s.id);
            let taken = here.is_some_and(|h| {
                !list.iter().any(|(_, _, id)| {
                    items
                        .get(id)
                        .and_then(|i| self.engine_sub(i))
                        .is_some_and(|s| s.id == h)
                })
            });
            for (n, (_, at, id)) in list.into_iter().enumerate() {
                if n > 0 || taken {
                    let why = if taken {
                        "already_subscribed_here"
                    } else {
                        "second_subscription"
                    };
                    targets.insert(
                        id,
                        Target::Access {
                            until: Some(at),
                            why: vec![why.into()],
                        },
                    );
                }
            }
        }
        for i in items.values_mut() {
            let Doc::Subscription(x) = i.doc.clone() else {
                continue;
            };
            self.out.missing(
                "payment-provider customer ids (kept here for moving cards)",
                u64::from(x.provider_customer_id.is_some()),
            );
            if i.dismissed() {
                // What access it has stays; it stops renewing.
                self.stop(i, &x);
                i.state = MoveState::Dismissed;
                i.why.clear();
                continue;
            }
            let mut t = targets.remove(&i.id).unwrap_or(Target::Hold(vec![]));
            if i.absent && i.fix.is_none() {
                let absent = "absent_from_newer_export".to_string();
                match &mut t {
                    Target::Renew { at, .. } => {
                        t = Target::Access {
                            until: Some(i.written["at"].as_i64().unwrap_or(*at)),
                            why: vec![absent],
                        };
                    }
                    Target::Hold(why) => {
                        why.retain(|w| w != "renewal_date_has_passed");
                        why.insert(0, absent);
                    }
                    _ => {}
                }
            }
            if x.coupon.is_some() && !matches!(t, Target::Renew { .. }) {
                self.out
                    .missing("coupon codes of members who do not renew here", 1);
            }
            match self.user_of(&x.member_id) {
                Ok(user) => self.subscription(i, &x, &user, t),
                Err(why) if why[0] == "member_dismissed" => {
                    i.state = MoveState::Dismissed;
                    i.why.clear();
                }
                Err(mut why) => {
                    if let Target::Hold(w) = t {
                        why.extend(w);
                    }
                    i.hold(why);
                }
            }
        }
        self.items.insert(K::Subscription, items);
    }

    fn engine_sub(&self, i: &Item) -> Option<&studio_billing::Subscription> {
        let id = self.work.link(Link::Import, i.server_id.as_deref()?)?;
        self.work.engine.subscription(SubscriptionId(id)).ok()
    }

    /// End an engine subscription that has not charged yet. One that has is
    /// left alone.
    fn stop(&mut self, i: &mut Item, x: &PlanSubscription) {
        let Some(sub) = self.engine_sub(i).filter(|s| s.is_live()) else {
            return;
        };
        if !sub.imported_pending || (sub.current_end.0 <= self.at && !sub.import_held) {
            self.out
                .keep(format!("{}: already billed here", x.member_email));
            return;
        }
        let id = sub.id;
        let key = import_stop_key(i.server_id.as_deref().unwrap_or(""), id.0);
        // Cannot fail for a live subscription at the engine's own time.
        let _ = self.work.engine.cancel(
            &mut Refuse,
            id,
            CancelMode::Immediately,
            Timestamp(self.at),
            &key,
        );
    }

    /// While the old platform still charges, nothing imported may come due.
    fn charge_or_wait(&mut self, id: SubscriptionId) -> Result<(), String> {
        let at = Timestamp(self.at);
        let r = if self.cut_over {
            self.work.engine.release_import(id, at)
        } else {
            self.work.engine.hold_import(id, at)
        };
        r.map_err(refused)
    }

    /// Move only the renewal date, for a subscription somebody changed here.
    fn redate(&mut self, id: SubscriptionId, at: i64) -> Result<(), String> {
        let same = self
            .work
            .engine
            .subscription(id)
            .is_ok_and(|s| s.current_end.0 == at);
        if !same {
            self.work
                .engine
                .redate_import(id, options(at, None), Timestamp(self.at))
                .map_err(refused)?;
        }
        self.charge_or_wait(id)
    }

    fn subscription(&mut self, i: &mut Item, x: &PlanSubscription, user: &str, mut t: Target) {
        // What happened to it here since the last pass comes first.
        let mut current = None;
        if let Some(sub) = self.engine_sub(i) {
            let stop = import_stop_key(i.server_id.as_deref().unwrap_or(""), sub.id.0);
            let untouched =
                sub.imported_pending && (sub.current_end.0 > self.at || sub.import_held);
            let done = if sub.is_live() {
                (!untouched).then_some("already billed here")
            } else {
                self.work
                    .engine
                    .answer(&stop)
                    .is_none()
                    .then_some("ended here")
            };
            if let Some(done) = done {
                self.out.keep(format!("{}: {done}", x.member_email));
                i.live();
                return;
            }
            if sub.is_live() {
                current = Some(sub.id);
                if sub.cancel_at_period_end {
                    i.written["cancelled_here"] = json!(true);
                }
                let plan = self.work.key_of(Link::Plan, sub.plan.0);
                if plan != i.written["plan"].as_str() {
                    i.written["plan_here"] = json!(plan);
                }
            }
        }
        let row = i.server_id.clone().unwrap_or_else(|| new_id("s"));
        i.server_id = Some(row.clone());
        if let Target::Renew { at, plan, .. } = &mut t {
            let at = *at;
            if i.written["cancelled_here"] == json!(true) {
                // They left here. The old platform may have renewed them once
                // more meanwhile: that time is theirs, and nothing follows.
                self.out.keep(format!("{}: cancelled here", x.member_email));
                if let Some(id) = current {
                    match self.redate(id, at) {
                        Ok(()) => {
                            i.written["at"] = json!(at);
                            let plan = i.written["plan"].as_str().unwrap_or_default().to_string();
                            self.sub_row(i, &row, user, &plan, "active", Some(at), true);
                            i.live();
                        }
                        Err(why) => self.refuse(i, x, user, &row, at, why),
                    }
                    return;
                }
                t = Target::Access {
                    until: Some(at),
                    why: vec![],
                };
            } else if let Some(key) = i.written["plan_here"].as_str().map(str::to_string) {
                self.out
                    .keep(format!("{}: changed plan here", x.member_email));
                if let Some(id) = current {
                    match self.redate(id, at) {
                        Ok(()) => {
                            i.written["at"] = json!(at);
                            self.sub_row(i, &row, user, &key, "active", Some(at), true);
                            self.renews(user, x, at, &key);
                            i.live();
                        }
                        Err(why) => self.refuse(i, x, user, &row, at, why),
                    }
                    return;
                }
                if let Some(spec) = self.server.plans.get(&key).and_then(|p| plan_spec(p).ok()) {
                    *plan = Priced {
                        paying: spec.price,
                        spec,
                    };
                }
            }
        }
        match t {
            Target::Renew { plan, at, coupon } => {
                match self.renew(i, user, &row, &plan, at, coupon) {
                    Ok(()) => {
                        self.renews(user, x, at, &plan.spec.id);
                        self.sub_row(i, &row, user, &plan.spec.id, "active", Some(at), true);
                        i.live();
                    }
                    Err(why) => self.refuse(i, x, user, &row, at, why),
                }
            }
            Target::Access { until, why } => {
                self.stop(i, x);
                self.access(i, x, user, &row, until, false);
                self.out.access_only += 1;
                self.out.app_store +=
                    u64::from(app_store(x) && matches!(x.status.as_str(), "active" | "trialing"));
                if why.is_empty() {
                    i.live();
                } else {
                    i.hold(why);
                }
            }
            Target::Over { at } => {
                self.stop(i, x);
                self.access(i, x, user, &row, at, true);
                i.live();
            }
            Target::Hold(why) => {
                // It was set up to renew from an earlier export and is now in
                // doubt: no charge, but what was paid for stays.
                let until = i.written["at"].as_i64();
                if i.written["mode"] == json!("renew") {
                    self.stop(i, x);
                    self.access(i, x, user, &row, until, false);
                } else if i.written["mode"].is_null() {
                    i.server_id = None;
                }
                i.hold(why);
            }
        }
    }

    /// The engine said no: access to the date, no charge, and a person looks.
    fn refuse(
        &mut self,
        i: &mut Item,
        x: &PlanSubscription,
        user: &str,
        row: &str,
        at: i64,
        why: String,
    ) {
        self.stop(i, x);
        self.access(i, x, user, row, Some(at), false);
        i.hold(vec![why]);
    }

    /// Count a subscription that renews here.
    fn renews(&mut self, user: &str, x: &PlanSubscription, at: i64, plan: &str) {
        self.out.renew_here += 1;
        self.out.cards_could_move += u64::from(x.billing_movable);
        let has_card = self
            .work
            .member(user)
            .and_then(|m| self.work.engine.member(m).ok())
            .is_some_and(|m| m.payment_method.is_some());
        self.out.cards_needed += u64::from(!has_card);
        if self.out.samples.len() < 8 {
            let plan = self.server.plans.get(plan).map(|p| p.name.clone());
            self.out
                .samples
                .push(json!({"email": x.member_email, "renews_at": at, "plan": plan}));
        }
    }

    /// A row in `subscriptions` that only gives access (or records that there
    /// is none any more).
    fn access(
        &mut self,
        i: &mut Item,
        x: &PlanSubscription,
        user: &str,
        row: &str,
        until: Option<i64>,
        over: bool,
    ) {
        let plan = x
            .plan_id
            .as_ref()
            .and_then(|p| self.plans.get(p))
            .and_then(|p| p.as_ref().ok())
            .map(|p| p.spec.id.clone());
        let plan = plan.unwrap_or_else(|| self.access_plan());
        rewrite(
            i,
            json!({"mode": if over { "over" } else { "access" }, "at": until, "plan": plan}),
        );
        let status = if over { "canceled" } else { "active" };
        self.sub_row(i, row, user, &plan, status, until, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn sub_row(
        &mut self,
        i: &Item,
        row: &str,
        user: &str,
        plan: &str,
        status: &str,
        at: Option<i64>,
        billed: bool,
    ) {
        self.writes.subs.push(json!([
            row,
            i.id,
            user,
            plan,
            status,
            at,
            i64::from(billed),
            self.now
        ]));
    }

    /// The plan row that access without a priced plan is attached to.
    fn access_plan(&mut self) -> String {
        const SOURCE: &str = "move-access";
        if let Some(p) = &self.access_plan {
            return p.clone();
        }
        let row = Plan {
            id: new_id("p"),
            name: "Access".into(),
            price_cents: 0,
            currency: "USD".into(),
            interval: "once".into(),
            active: false,
            trial_days: 0,
        };
        self.write_plan(&row, SOURCE);
        self.access_plan = Some(row.id.clone());
        row.id
    }

    fn renew(
        &mut self,
        i: &mut Item,
        user: &str,
        row: &str,
        plan: &Priced,
        at: i64,
        coupon: Option<(String, CouponTerm)>,
    ) -> Result<(), String> {
        if at <= self.at {
            return Err("renewal_date_has_passed".into());
        }
        let now = Timestamp(self.at);
        self.work
            .open(&(self.config)(plan.spec.currency))
            .map_err(refused)?;
        let terms = serde_json::to_value(&coupon).unwrap_or(Value::Null);
        let want = json!({
            "mode": "renew", "at": at, "plan": plan.spec.id, "price": plan.paying, "coupon": terms,
        });
        let live = self.engine_sub(i).filter(|x| x.is_live()).map(|s| s.id);
        let as_before = |f: &str| i.written[f] == want[f];
        if let Some(id) = live
            && as_before("plan")
            && as_before("price")
            && as_before("coupon")
        {
            self.redate(id, at)?;
            rewrite(i, want);
            return Ok(());
        }
        let engine_plan = self.work.ensure_plan(&plan.spec).map_err(refused)?;
        // A member moves at the price they pay now, or not without a person.
        let asked = self
            .work
            .engine
            .plan(engine_plan)
            .ok()
            .and_then(|p| p.price_at(now));
        if asked != Some(plan.paying) {
            return Err("price_differs_here".into());
        }
        if let Some(id) = live {
            if as_before("coupon") {
                self.work
                    .engine
                    .update_import(id, engine_plan, options(at, None), now)
                    .map_err(refused)?;
                self.charge_or_wait(id)?;
                rewrite(i, want);
                return Ok(());
            }
            // Another discount: start over, before anything was charged.
            let key = import_stop_key(row, id.0);
            self.work
                .engine
                .cancel(&mut Refuse, id, CancelMode::Immediately, now, &key)
                .map_err(refused)?;
        }
        let coupon = match coupon {
            None => None,
            Some((code, t)) => Some(self.engine_coupon(&code, &t)?),
        };
        let m = self.work.ensure_member(user).map_err(refused)?;
        let nth = self
            .work
            .engine
            .member(m)
            .map(|x| x.subscriptions.len())
            .unwrap_or(0);
        let sub = self
            .work
            .engine
            .import_subscription(
                &mut Refuse,
                m,
                engine_plan,
                options(at, coupon),
                now,
                &format!("import-{row}-{nth}"),
            )
            .map_err(refused)?;
        self.work.add_link(Link::Import, row, sub.0);
        self.charge_or_wait(sub)?;
        rewrite(i, want);
        Ok(())
    }

    fn engine_coupon(&mut self, code: &str, t: &CouponTerm) -> Result<CouponId, String> {
        let key = format!("{code}|{t:?}");
        if let Some(id) = self.work.link(Link::Coupon, &key) {
            return Ok(CouponId(id));
        }
        let kind = match (t.percent_bps, t.amount_cents) {
            (Some(bps), _) => CouponKind::Percent { bps },
            (None, Some(amount)) => CouponKind::Fixed { amount },
            (None, None) => return Err("coupon_value_unknown".into()),
        };
        let id = self
            .work
            .engine
            .create_coupon(
                SELF,
                NewCoupon {
                    name: code.to_string(),
                    kind,
                    duration: if t.once {
                        CouponDuration::Once
                    } else {
                        CouponDuration::Forever
                    },
                },
            )
            .map_err(refused)?;
        self.work.add_link(Link::Coupon, &key, id.0);
        Ok(id)
    }

    fn purchases(&mut self) {
        // Several purchases can cover one title. What counts is the longest
        // of them, now and after the last pass.
        type Until = HashMap<(String, String), i64>;
        fn add(m: &mut Until, w: &Value, user: &str) {
            let until = w["until"].as_i64().unwrap_or(0);
            for v in w["videos"].as_array().into_iter().flatten() {
                if let Some(v) = v.as_str() {
                    let e = m.entry((user.into(), v.into())).or_insert(until);
                    *e = until.max(*e);
                }
            }
        }
        let (mut last, mut next) = (Until::new(), Until::new());
        let mut items = self.items.remove(&K::Purchase).unwrap_or_default();
        for i in items.values_mut() {
            let Doc::Purchase(p) = i.doc.clone() else {
                continue;
            };
            self.out.missing(
                "coupon codes used on purchases",
                u64::from(p.coupon.is_some()),
            );
            if let Some(user) = &i.server_id {
                add(&mut last, &i.written, user);
            }
            if i.dismissed() {
                i.state = MoveState::Dismissed;
                i.why.clear();
            } else {
                match self.purchase(i, &p) {
                    Ok((user, until, videos)) => {
                        i.written = json!({"until": until, "videos": videos});
                        i.server_id = Some(user);
                        i.live();
                    }
                    // Anything given before stays until a person decides.
                    Err(why) if why[0] == "member_dismissed" => {
                        i.state = MoveState::Dismissed;
                        i.why.clear();
                    }
                    Err(why) => i.hold(why),
                }
            }
            if let Some(user) = &i.server_id {
                add(&mut next, &i.written, user);
            }
        }
        self.items.insert(K::Purchase, items);
        let mut keys: Vec<_> = last.keys().chain(next.keys()).cloned().collect();
        keys.sort();
        keys.dedup();
        for key in keys {
            let here = self.server.rentals.get(&key).copied();
            let new = next.get(&key).copied().unwrap_or(0);
            let new = match here {
                // Longer access given here by staff stays.
                Some(h) if last.get(&key) != Some(&h) => h.max(new),
                _ => new,
            };
            if here != Some(new) && self.server.videos.contains_key(&key.1) {
                self.writes.rentals.push(json!([key.0, key.1, new]));
                self.server.rentals.insert(key, new);
            }
        }
    }

    fn purchase(
        &self,
        i: &Item,
        p: &PlanPurchase,
    ) -> Result<(String, i64, Vec<String>), Vec<String>> {
        let user = self.user_of(&p.member_id)?;
        let until = match &i.fix {
            Some(Fix::Access { at }) => at.unwrap_or(FOREVER),
            fix => {
                let accepted = matches!(fix, Some(Fix::Accept { .. })) && p.kind == "purchase";
                if !p.needs_human.is_empty() && !accepted {
                    return Err(p.needs_human.clone());
                }
                if p.kind == "purchase" {
                    FOREVER
                } else {
                    p.expires_at
                        .as_deref()
                        .and_then(parse_utc)
                        .ok_or_else(|| vec!["date_missing".to_string()])?
                }
            }
        };
        let titles = p
            .product_id
            .as_ref()
            .and_then(|x| self.decisions.titles.get(x))
            .filter(|t| !t.is_empty())
            .ok_or_else(|| vec!["titles_unknown".to_string()])?;
        let videos: Vec<String> = titles.iter().filter_map(|t| self.server_video(t)).collect();
        if videos.len() < titles.len() {
            return Err(vec!["title_held".into()]);
        }
        Ok((user, until, videos))
    }

    fn ask(&mut self) {
        let mut codes: BTreeMap<String, u64> = BTreeMap::new();
        for i in self
            .items
            .get(&K::Subscription)
            .into_iter()
            .flat_map(|m| m.values())
        {
            if let Doc::Subscription(x) = &i.doc
                && let Some(c) = &x.coupon
                && matches!(x.status.as_str(), "active" | "trialing")
                && x.billing_platform == "stripe"
            {
                *codes.entry(c.clone()).or_default() += 1;
            }
        }
        for (code, n) in codes {
            if !self.decisions.coupons.contains_key(&code) {
                self.out
                    .questions
                    .push(json!({"ask": "coupon", "code": code, "members": n}));
            }
        }
        let mut products: BTreeMap<String, u64> = BTreeMap::new();
        for i in self
            .items
            .get(&K::Purchase)
            .into_iter()
            .flat_map(|m| m.values())
        {
            if let Doc::Purchase(p) = &i.doc
                && let Some(x) = &p.product_id
            {
                *products.entry(x.clone()).or_default() += 1;
            }
        }
        for (id, n) in products {
            if !self.decisions.titles.contains_key(&id) {
                let name = match self.item(K::Product, &id).map(|i| &i.doc) {
                    Some(Doc::Product(p)) => p.name.clone(),
                    _ => None,
                };
                self.out
                    .questions
                    .push(json!({"ask": "titles", "product": id, "name": name, "members": n}));
            }
        }
    }

    fn finish(&mut self) {
        let items = std::mem::take(&mut self.items);
        for (k, list) in &items {
            for i in list.values() {
                let row = i.row(*k);
                let c = self.out.count(*k);
                c.total += 1;
                match i.state {
                    MoveState::Live => c.live += 1,
                    MoveState::Held => c.held += 1,
                    MoveState::Dismissed => c.dismissed += 1,
                }
                c.absent += u64::from(i.absent);
                let text = row.to_string();
                let changed = i.stored.as_deref() != Some(&text);
                if i.fresh {
                    c.created += 1;
                } else if changed {
                    c.updated += 1;
                } else {
                    c.unchanged += 1;
                }
                if changed {
                    self.writes.items.push(row);
                }
                if i.state == MoveState::Held {
                    for w in &i.why {
                        *self.out.held_by_reason.entry(w.clone()).or_default() += 1;
                    }
                }
                if i.absent
                    && let Doc::Member(m) = &i.doc
                    && self.out.absent_members.len() < LIST_MAX
                {
                    self.out.absent_members.push(m.email.clone());
                }
            }
        }
    }
}

fn refused(e: studio_billing::BillingError) -> String {
    format!("refused: {e}")
}

fn app_store(x: &PlanSubscription) -> bool {
    matches!(
        x.billing_platform.as_str(),
        "apple" | "google" | "roku" | "amazon"
    )
}

/// Replace what was written for a subscription, except what the member did
/// here: that is remembered for good.
fn rewrite(i: &mut Item, mut new: Value) {
    for k in ["cancelled_here", "plan_here"] {
        if !i.written[k].is_null() {
            new[k] = i.written[k].clone();
        }
    }
    i.written = new;
}

fn options(at: i64, coupon: Option<CouponId>) -> ImportOptions {
    ImportOptions {
        next_renewal_at: Timestamp(at),
        anchor_day: None,
        coupon,
    }
}

fn member_name(m: &PlanMember) -> String {
    clean(m.full_name.as_deref().unwrap_or(""), 80, false)
}

fn plan_docs(plan: &ImportPlan) -> Vec<(MoveKind, String, Doc)> {
    let mut v = Vec::new();
    macro_rules! all {
        ($k:ident, $list:expr) => {
            v.extend(
                $list
                    .iter()
                    .map(|x| (K::$k, x.id.clone(), Doc::$k(x.clone()))),
            )
        };
    }
    all!(Product, plan.products);
    all!(Plan, plan.plans);
    all!(Video, plan.videos);
    all!(Collection, plan.collections);
    all!(Member, plan.members);
    all!(Subscription, plan.subscriptions);
    all!(Purchase, plan.purchases);
    v
}

type Items = BTreeMap<MoveKind, BTreeMap<String, Item>>;

/// Lay a newer plan over what is stored. Returns the ids that were replaced.
fn merge(items: &mut Items, plan: &ImportPlan) -> Vec<(&'static str, String)> {
    let docs = plan_docs(plan);
    let incoming: HashSet<(MoveKind, &str)> =
        docs.iter().map(|(k, id, _)| (*k, id.as_str())).collect();
    let mut natural: HashMap<(MoveKind, String), String> = HashMap::new();
    for (k, list) in items.iter_mut() {
        for i in list.values_mut() {
            let was = std::mem::replace(&mut i.absent, !incoming.contains(&(*k, i.id.as_str())));
            if i.absent && !was {
                // Whatever a person said, they said it about a member who
                // was still there.
                i.fix.take_if(|f| matches!(f, Fix::Renew { .. }));
            }
            if i.absent
                && let Some(n) = i.doc.natural()
            {
                natural.insert((*k, n), i.id.clone());
            }
        }
    }
    let mut gone = Vec::new();
    for (k, id, doc) in docs {
        let list = items.entry(k).or_default();
        if !list.contains_key(&id)
            && let Some(old) = doc.natural().and_then(|n| natural.get(&(k, n)))
            && let Some(mut i) = list.remove(old)
        {
            // The same member under an id made from other evidence.
            gone.push((k.as_str(), old.clone()));
            i.id = id.clone();
            i.absent = false;
            i.stored = Some(String::new());
            list.insert(id.clone(), i);
        }
        match list.get_mut(&id) {
            Some(i) => {
                // The export now says it clearly: that counts, not what a
                // person had to fill in before.
                if doc.flags().is_empty() && doc.text() != i.doc.text() {
                    i.fix.take_if(|f| *f != Fix::Dismiss);
                }
                i.doc = doc;
            }
            None => {
                list.insert(
                    id.clone(),
                    Item {
                        id,
                        doc,
                        state: MoveState::Held,
                        why: Vec::new(),
                        notes: Vec::new(),
                        written: json!({}),
                        server_id: None,
                        fix: None,
                        absent: false,
                        stored: None,
                        fresh: true,
                    },
                );
            }
        }
    }
    gone
}

const CHUNK: usize = 5_000;

/// What a pass is asked to do.
pub struct Pass<'a> {
    /// A newer export, or `None` for what is already stored.
    pub plan: Option<ImportPlan>,
    pub scope: Scope,
    /// A person's decision about one thing.
    pub fix: Option<(MoveKind, &'a str, Fix)>,
    /// New answers to the questions, or `None` for the stored ones.
    pub decisions: Option<Decisions>,
    /// This is the final export: renewals are charged here from now on.
    /// Stays so once it has been said.
    pub cut_over: bool,
    /// The move being applied and the digest it was previewed with.
    pub mark: Option<(&'a str, &'a str)>,
    /// `false`: a preview, nothing is changed.
    pub write: bool,
}

impl TenantDb {
    /// See the module documentation.
    pub async fn move_settle(&self, pass: Pass<'_>) -> DbResult<MoveResult> {
        let _lock = self.billing_lock().await;
        let mut tx = if pass.write {
            self.durable.begin_with("BEGIN IMMEDIATE").await?
        } else {
            self.durable.begin().await?
        };
        let c = &mut *tx;
        if pass.write
            && self
                .q("SELECT 1 FROM billing_pending WHERE tenant_id = ?1")
                .fetch_optional(&mut *c)
                .await?
                .is_some()
        {
            return Err(DbError::Busy);
        }
        if let Some((id, digest)) = pass.mark {
            // Whoever previewed something else in the meantime wins.
            let r = self
                .q("UPDATE moves SET status = 'applied', applied_at = ?4 WHERE tenant_id = ?1 AND id = ?2 AND digest = ?3 AND status = 'previewed'")
                .bind(id)
                .bind(digest)
                .bind(now())
                .execute(&mut *c)
                .await?;
            if r.rows_affected() != 1 {
                return Err(DbError::Conflict);
            }
        }
        let clock = std::time::Instant::now();
        let settings = self.move_settings_in(c).await?;
        let cut_over = settings.cut_over || pass.cut_over;
        let decisions = pass.decisions.unwrap_or(settings.decisions);
        let mut items = self.move_items_in(c, &pass.scope).await?;
        let gone = match &pass.plan {
            Some(p) => merge(&mut items, p),
            None => Vec::new(),
        };
        drop(pass.plan);
        if let Some((k, id, f)) = pass.fix {
            let i = items
                .get_mut(&k)
                .and_then(|m| m.get_mut(id))
                .filter(|i| i.state == MoveState::Held)
                .ok_or(DbError::NotFound)?;
            i.fix = Some(f);
        }
        let server = self.move_server(c, &items, &pass.scope).await?;
        let want = Want {
            users: server.users.keys().cloned().collect(),
            imports: items
                .get(&K::Subscription)
                .into_iter()
                .flat_map(|m| m.values())
                .filter_map(|i| i.server_id.clone())
                .collect(),
            ..Want::default()
        };
        let work = self.billing_load_in(c, &want, None).await?;
        let access_plan: Option<String> = self
            .qs("SELECT id FROM plans WHERE tenant_id = ?1 AND source_id = 'move-access'")
            .fetch_optional(&mut *c)
            .await?;
        let loaded = clock.elapsed();
        let me = self.clone();
        let mut st = Settle {
            now: now(),
            at: work.at.0,
            decisions,
            cut_over,
            items,
            server,
            work,
            writes: Writes {
                gone_items: gone,
                ..Writes::default()
            },
            out: MoveResult::default(),
            plans: HashMap::new(),
            currency: settings.currency.as_deref().and_then(Currency::from_code),
            access_plan,
            config: Box::new(move |c| me.billing_config(c)),
        };
        // Tens of thousands of members take a while: not on an async worker.
        let st = tokio::task::spawn_blocking(move || {
            // Titles before prices: a one-off price needs its title.
            st.products();
            st.videos();
            st.plan_rows();
            st.collections();
            st.members();
            st.subscriptions();
            st.purchases();
            st.ask();
            st.finish();
            st
        })
        .await
        .map_err(|e| DbError::Billing(format!("move: {e}")))?;
        let settled = clock.elapsed();
        let Settle {
            writes,
            work,
            out,
            decisions,
            currency,
            ..
        } = st;
        if !pass.write {
            tx.rollback().await?;
            return Ok(out);
        }
        self.move_write(&mut tx, writes).await?;
        self.billing_write(&mut tx, &work).await?;
        self.q("INSERT INTO move_settings (tenant_id, decisions, cut_over, currency) VALUES (?1, ?2, ?3, ?4) \
                ON CONFLICT (tenant_id) DO UPDATE SET decisions = excluded.decisions, cut_over = excluded.cut_over, currency = excluded.currency")
            .bind(json(&decisions)?)
            .bind(cut_over)
            .bind(currency.map(|c| c.code()))
            .execute(&mut *tx)
            .await?;
        if let Some((id, _)) = pass.mark {
            self.q("UPDATE moves SET summary = json_set(COALESCE(summary, '{}'), '$.result', json(?3)) WHERE tenant_id = ?1 AND id = ?2")
                .bind(id)
                .bind(json(&out)?)
                .execute(&mut *tx)
                .await?;
        } else if pass.scope == Scope::All {
            // What is still open is shown with the last export.
            self.q("UPDATE moves SET summary = json_set(summary, '$.result.questions', json(?2)) WHERE tenant_id = ?1 AND status = 'applied' \
                    AND applied_at = (SELECT MAX(applied_at) FROM moves WHERE tenant_id = ?1)")
                .bind(json(&out.questions)?)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        // Other studios cannot write while this holds the database.
        tracing::info!(
            tenant = %self.tenant_id(),
            load_ms = loaded.as_millis() as u64,
            settle_ms = (settled - loaded).as_millis() as u64,
            write_ms = (clock.elapsed() - settled).as_millis() as u64,
            "move written"
        );
        Ok(out)
    }

    async fn move_settings_in(&self, c: &mut SqliteConnection) -> DbResult<MoveSettings> {
        let row = self
            .q("SELECT decisions, cut_over, currency FROM move_settings WHERE tenant_id = ?1")
            .fetch_optional(&mut *c)
            .await?;
        Ok(match row {
            None => MoveSettings::default(),
            Some(r) => MoveSettings {
                decisions: serde_json::from_str(r.get("decisions"))
                    .map_err(|_| DbError::Billing("move decisions".into()))?,
                cut_over: r.get::<i64, _>("cut_over") != 0,
                currency: r.get("currency"),
            },
        })
    }

    pub async fn move_settings(&self) -> DbResult<MoveSettings> {
        let mut c = self.pool.acquire().await?;
        self.move_settings_in(&mut c).await
    }

    async fn move_items_in(&self, c: &mut SqliteConnection, scope: &Scope) -> DbResult<Items> {
        let rows = match scope {
            Scope::All => {
                self.q("SELECT kind, id, state, why, notes, doc, written, server_id, fix, absent FROM move_items WHERE tenant_id = ?1")
                    .fetch_all(&mut *c)
                    .await?
            }
            Scope::Owner(o) => {
                self.q("SELECT kind, id, state, why, notes, doc, written, server_id, fix, absent FROM move_items WHERE tenant_id = ?1 AND (owner = ?2 OR owner IS NULL)")
                    .bind(o)
                    .fetch_all(&mut *c)
                    .await?
            }
        };
        let mut items = Items::new();
        for r in rows {
            let kind: String = r.get("kind");
            let bad = |what: &str| DbError::Billing(format!("move item: {what}"));
            let k = MoveKind::parse(&kind).ok_or_else(|| bad("kind"))?;
            let list = |s: String| serde_json::from_str(&s).unwrap_or_default();
            let mut i = Item {
                id: r.get("id"),
                doc: Doc::parse(k, r.get("doc")).map_err(|_| bad("document"))?,
                state: MoveState::parse(r.get("state")),
                why: list(r.get("why")),
                notes: list(r.get("notes")),
                written: serde_json::from_str(r.get("written")).map_err(|_| bad("written"))?,
                server_id: r.get("server_id"),
                fix: match r.get::<Option<String>, _>("fix") {
                    Some(f) => Some(serde_json::from_str(&f).map_err(|_| bad("decision"))?),
                    None => None,
                },
                absent: r.get::<i64, _>("absent") != 0,
                stored: None,
                fresh: false,
            };
            i.stored = Some(i.row(k).to_string());
            items.entry(k).or_default().insert(i.id.clone(), i);
        }
        Ok(items)
    }

    async fn move_server(
        &self,
        c: &mut SqliteConnection,
        items: &Items,
        scope: &Scope,
    ) -> DbResult<Server> {
        let mut s = Server::default();
        let plans: Vec<Plan> = self
            .qa("SELECT id, name, price_cents, currency, interval, active, trial_days FROM plans WHERE tenant_id = ?1")
            .fetch_all(&mut *c)
            .await?;
        s.plans = plans.into_iter().map(|p| (p.id.clone(), p)).collect();
        let mut tags: HashMap<String, Vec<String>> = HashMap::new();
        for r in self
            .q("SELECT video_id, tag FROM video_tags WHERE tenant_id = ?1 ORDER BY tag")
            .fetch_all(&mut *c)
            .await?
        {
            tags.entry(r.get("video_id"))
                .or_default()
                .push(r.get("tag"));
        }
        for r in self
            .q("SELECT id, title, description, access, state, publish_at, media_status FROM videos WHERE tenant_id = ?1")
            .fetch_all(&mut *c)
            .await?
        {
            let id: String = r.get("id");
            s.videos.insert(
                id.clone(),
                VideoRow {
                    title: r.get("title"),
                    description: r.get("description"),
                    access: r.get("access"),
                    state: r.get("state"),
                    publish_at: r.get("publish_at"),
                    ready: r.get::<String, _>("media_status") == "ready",
                    tags: tags.remove(&id).unwrap_or_default(),
                },
            );
        }
        let mut inside: HashMap<String, Vec<String>> = HashMap::new();
        for r in self
            .q("SELECT collection_id, video_id FROM collection_items WHERE tenant_id = ?1 ORDER BY position, video_id")
            .fetch_all(&mut *c)
            .await?
        {
            inside
                .entry(r.get("collection_id"))
                .or_default()
                .push(r.get("video_id"));
        }
        for r in self
            .q("SELECT id, title, description, kind FROM collections WHERE tenant_id = ?1")
            .fetch_all(&mut *c)
            .await?
        {
            let id: String = r.get("id");
            s.collections.insert(
                id.clone(),
                CollectionRow {
                    title: r.get("title"),
                    description: r.get("description"),
                    kind: r.get("kind"),
                    items: inside.remove(&id).unwrap_or_default(),
                },
            );
        }
        for r in self
            .q("SELECT video_id, kind, price_cents FROM offers WHERE tenant_id = ?1 AND active = 1")
            .fetch_all(&mut *c)
            .await?
        {
            s.offers
                .insert((r.get("video_id"), r.get("kind")), r.get("price_cents"));
        }
        let users = match scope {
            Scope::All => {
                self.q("SELECT id, email, name FROM users WHERE tenant_id = ?1")
                    .fetch_all(&mut *c)
                    .await?
            }
            Scope::Owner(_) => {
                let (mut ids, mut emails) = (Vec::new(), Vec::new());
                for i in items.get(&K::Member).into_iter().flat_map(|m| m.values()) {
                    ids.extend(i.server_id.clone());
                    if let Doc::Member(m) = &i.doc {
                        emails.push(m.email.clone());
                    }
                }
                self.q("SELECT id, email, name FROM users WHERE tenant_id = ?1 AND id IN (SELECT value FROM json_each(?2)) \
                        UNION SELECT id, email, name FROM users WHERE tenant_id = ?1 AND email IN (SELECT value FROM json_each(?3))")
                    .bind(json(&ids)?)
                    .bind(json(&emails)?)
                    .fetch_all(&mut *c)
                    .await?
            }
        };
        for r in users {
            let (id, email): (String, String) = (r.get("id"), r.get("email"));
            s.by_email.insert(email.clone(), id.clone());
            s.users.insert(id, (email, r.get("name")));
        }
        for r in self
            .q("SELECT user_id, video_id, until FROM rentals WHERE tenant_id = ?1 AND (?2 IS NULL OR user_id IN (SELECT value FROM json_each(?2)))")
            .bind(match scope {
                Scope::All => None,
                Scope::Owner(_) => Some(json(&s.users.keys().collect::<Vec<_>>())?),
            })
            .fetch_all(&mut *c)
            .await?
        {
            s.rentals
                .insert((r.get("user_id"), r.get("video_id")), r.get("until"));
        }
        Ok(s)
    }

    async fn bulk(
        &self,
        c: &mut SqliteConnection,
        sql: &'static str,
        rows: &[Value],
    ) -> DbResult<()> {
        for part in rows.chunks(CHUNK) {
            self.q(sql).bind(json(&part)?).execute(&mut *c).await?;
        }
        Ok(())
    }

    async fn move_write(&self, c: &mut SqliteConnection, w: Writes) -> DbResult<()> {
        self.bulk(c, "INSERT INTO plans (tenant_id, id, source_id, name, price_cents, currency, interval, active, trial_days, created_at) \
            SELECT ?1, value ->> 0, value ->> 1, value ->> 2, value ->> 3, value ->> 4, value ->> 5, value ->> 6, value ->> 7, value ->> 8 FROM json_each(?2) WHERE true \
            ON CONFLICT (tenant_id, id) DO UPDATE SET name = excluded.name, price_cents = excluded.price_cents, active = excluded.active, trial_days = excluded.trial_days", &w.plans).await?;
        self.bulk(c, "INSERT INTO videos (tenant_id, id, source_id, title, description, access, state, publish_at, created_at, updated_at) \
            SELECT ?1, value ->> 0, value ->> 1, value ->> 2, value ->> 3, value ->> 4, value ->> 5, value ->> 6, value ->> 7, value ->> 7 FROM json_each(?2) WHERE true \
            ON CONFLICT (tenant_id, id) DO UPDATE SET title = excluded.title, description = excluded.description, access = excluded.access, state = excluded.state, publish_at = excluded.publish_at, updated_at = excluded.updated_at", &w.videos).await?;
        for (video, tags) in &w.tags {
            self.q("DELETE FROM video_tags WHERE tenant_id = ?1 AND video_id = ?2")
                .bind(video)
                .execute(&mut *c)
                .await?;
            self.q("INSERT OR IGNORE INTO video_tags (tenant_id, video_id, tag) SELECT ?1, ?2, value FROM json_each(?3)")
                .bind(video)
                .bind(json(tags)?)
                .execute(&mut *c)
                .await?;
        }
        self.bulk(c, "INSERT INTO collections (tenant_id, id, source_id, title, description, kind, state, position, created_at) \
            SELECT ?1, value ->> 0, value ->> 1, value ->> 2, value ->> 3, value ->> 4, 'published', value ->> 5, value ->> 6 FROM json_each(?2) WHERE true \
            ON CONFLICT (tenant_id, id) DO UPDATE SET title = excluded.title, description = excluded.description, kind = excluded.kind", &w.collections).await?;
        for (id, videos) in &w.collection_items {
            self.q("DELETE FROM collection_items WHERE tenant_id = ?1 AND collection_id = ?2")
                .bind(id)
                .execute(&mut *c)
                .await?;
            self.q("INSERT OR IGNORE INTO collection_items (tenant_id, collection_id, video_id, position) SELECT ?1, ?2, value, key FROM json_each(?3)")
                .bind(id)
                .bind(json(videos)?)
                .execute(&mut *c)
                .await?;
        }
        for (id, email, name) in &w.users {
            self.q("UPDATE users SET email = ?3, name = ?4 WHERE tenant_id = ?1 AND id = ?2")
                .bind(id)
                .bind(email)
                .bind(name)
                .execute(&mut *c)
                .await?;
        }
        self.bulk(c, "INSERT INTO users (tenant_id, id, source_id, email, name, role, created_at) \
            SELECT ?1, value ->> 0, value ->> 1, value ->> 2, value ->> 3, 'member', value ->> 4 FROM json_each(?2)", &w.new_users).await?;
        self.bulk(c, "INSERT INTO subscriptions (tenant_id, id, source_id, user_id, plan_id, status, next_renewal_at, billed, created_at) \
            SELECT ?1, value ->> 0, value ->> 1, value ->> 2, value ->> 3, value ->> 4, value ->> 5, value ->> 6, value ->> 7 FROM json_each(?2) WHERE true \
            ON CONFLICT (tenant_id, id) DO UPDATE SET source_id = excluded.source_id, user_id = excluded.user_id, plan_id = excluded.plan_id, status = excluded.status, next_renewal_at = excluded.next_renewal_at, billed = excluded.billed", &w.subs).await?;
        self.bulk(
            c,
            "INSERT INTO rentals (tenant_id, user_id, video_id, until) \
            SELECT ?1, value ->> 0, value ->> 1, value ->> 2 FROM json_each(?2) WHERE true \
            ON CONFLICT (tenant_id, user_id, video_id) DO UPDATE SET until = excluded.until",
            &w.rentals,
        )
        .await?;
        self.bulk(c, "INSERT INTO offers (tenant_id, video_id, kind, price_cents, currency, updated_at) \
            SELECT ?1, value ->> 0, 'buy', value ->> 1, value ->> 2, value ->> 3 FROM json_each(?2) WHERE true \
            ON CONFLICT (tenant_id, video_id, kind) DO UPDATE SET price_cents = excluded.price_cents, active = 1, updated_at = excluded.updated_at", &w.offers).await?;
        for (kind, id) in &w.gone_items {
            self.q("DELETE FROM move_items WHERE tenant_id = ?1 AND kind = ?2 AND id = ?3")
                .bind(kind)
                .bind(id)
                .execute(&mut *c)
                .await?;
        }
        let t = now();
        for part in w.items.chunks(CHUNK) {
            self.q("INSERT INTO move_items (tenant_id, kind, id, owner, state, why, notes, doc, written, server_id, fix, absent, updated_at) \
                SELECT ?1, value ->> 0, value ->> 1, value ->> 2, value ->> 3, value ->> 4, value ->> 5, value ->> 6, value ->> 7, value ->> 8, value ->> 9, value ->> 10, ?3 FROM json_each(?2) WHERE true \
                ON CONFLICT (tenant_id, kind, id) DO UPDATE SET owner = excluded.owner, state = excluded.state, why = excluded.why, notes = excluded.notes, doc = excluded.doc, written = excluded.written, server_id = excluded.server_id, fix = excluded.fix, absent = excluded.absent, updated_at = excluded.updated_at")
                .bind(json(&part)?)
                .bind(t)
                .execute(&mut *c)
                .await?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- uploads

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct MoveRow {
    pub id: String,
    /// `open`, `previewed` or `applied`.
    pub status: String,
    pub options: String,
    pub digest: Option<String>,
    pub summary: Option<String>,
    pub created_at: i64,
    pub applied_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct MoveFile {
    pub name: String,
    pub blob: String,
    pub bytes: i64,
    pub sha256: String,
}

/// One thing in the list for a person.
#[derive(Clone, Debug)]
pub struct ListedItem {
    pub kind: MoveKind,
    pub id: String,
    pub why: Vec<String>,
    pub notes: Vec<String>,
    pub doc: Value,
    pub absent: bool,
}

impl TenantDb {
    /// Start a move. One that was not applied is forgotten.
    pub async fn move_start(&self) -> DbResult<String> {
        let id = new_id("mv");
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        self.q("DELETE FROM moves WHERE tenant_id = ?1 AND status <> 'applied'")
            .execute(&mut *tx)
            .await?;
        self.q("INSERT INTO moves (tenant_id, id, status, created_at) VALUES (?1, ?2, 'open', ?3)")
            .bind(&id)
            .bind(now())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// `false` if there is no such move, or it was applied.
    pub async fn move_discard(&self, id: &str) -> DbResult<bool> {
        let r = self
            .q("DELETE FROM moves WHERE tenant_id = ?1 AND id = ?2 AND status <> 'applied'")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn move_row(&self, id: &str) -> DbResult<Option<MoveRow>> {
        Ok(self
            .qa("SELECT id, status, options, digest, summary, created_at, applied_at FROM moves WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn move_latest(&self) -> DbResult<Option<MoveRow>> {
        Ok(self
            .qa("SELECT id, status, options, digest, summary, created_at, applied_at FROM moves WHERE tenant_id = ?1 ORDER BY status = 'applied', applied_at DESC LIMIT 1")
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn move_files(&self, id: &str) -> DbResult<Vec<MoveFile>> {
        Ok(self
            .qa("SELECT name, blob, bytes, sha256 FROM move_files WHERE tenant_id = ?1 AND move_id = ?2 ORDER BY name")
            .bind(id)
            .fetch_all(&self.pool)
            .await?)
    }

    /// Add files (a file of the same name is replaced). What was previewed is
    /// no longer what would be applied, so the preview is void. Returns the
    /// blobs that are no longer used.
    pub async fn move_add_files(
        &self,
        id: &str,
        files: &[MoveFile],
        max_files: usize,
        max_bytes: i64,
    ) -> DbResult<Vec<String>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let r = self
            .q("UPDATE moves SET status = 'open', digest = NULL, summary = NULL, report = NULL WHERE tenant_id = ?1 AND id = ?2 AND status <> 'applied'")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if r.rows_affected() == 0 {
            return Err(DbError::NotFound);
        }
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        let old: Vec<String> = self
            .qs("SELECT blob FROM move_files WHERE tenant_id = ?1 AND move_id = ?2 AND name IN (SELECT value FROM json_each(?3))")
            .bind(id)
            .bind(json(&names)?)
            .fetch_all(&mut *tx)
            .await?;
        for f in files {
            self.q("INSERT INTO move_files (tenant_id, move_id, name, blob, bytes, sha256) VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                    ON CONFLICT (tenant_id, move_id, name) DO UPDATE SET blob = excluded.blob, bytes = excluded.bytes, sha256 = excluded.sha256")
                .bind(id)
                .bind(&f.name)
                .bind(&f.blob)
                .bind(f.bytes)
                .bind(&f.sha256)
                .execute(&mut *tx)
                .await?;
        }
        let total = self
            .q("SELECT COUNT(*) AS n, COALESCE(SUM(bytes), 0) AS bytes FROM move_files WHERE tenant_id = ?1 AND move_id = ?2")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if total.get::<i64, _>("n") > max_files as i64 || total.get::<i64, _>("bytes") > max_bytes {
            return Err(DbError::Invalid("export_size"));
        }
        tx.commit().await?;
        Ok(old)
    }

    /// Keep what a preview showed. `false` if the move is gone or applied.
    pub async fn move_previewed(
        &self,
        id: &str,
        options: &str,
        digest: &str,
        summary: &str,
        report: &str,
    ) -> DbResult<bool> {
        let r = self
            .q("UPDATE moves SET status = 'previewed', options = ?3, digest = ?4, summary = ?5, report = ?6 WHERE tenant_id = ?1 AND id = ?2 AND status <> 'applied'")
            .bind(id)
            .bind(options)
            .bind(digest)
            .bind(summary)
            .bind(report)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn move_report(&self, id: &str) -> DbResult<Option<String>> {
        Ok(self
            .qs::<Option<String>>("SELECT report FROM moves WHERE tenant_id = ?1 AND id = ?2")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .flatten())
    }

    pub async fn move_forget_files(&self, id: &str) -> DbResult<()> {
        self.q("DELETE FROM move_files WHERE tenant_id = ?1 AND move_id = ?2")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// A page of what waits for a person, after `after` (kind, id).
    pub async fn move_held(
        &self,
        kind: Option<MoveKind>,
        after: Option<(MoveKind, &str)>,
        limit: i64,
    ) -> DbResult<Vec<ListedItem>> {
        let (k, i) = after.map_or(("", ""), |(k, i)| (k.as_str(), i));
        let rows = self
            .q("SELECT kind, id, why, notes, doc, absent FROM move_items WHERE tenant_id = ?1 AND state = 'held' \
                AND (kind, id) > (?2, ?3) AND (?4 IS NULL OR kind = ?4) ORDER BY kind, id LIMIT ?5")
            .bind(k)
            .bind(i)
            .bind(kind.map(MoveKind::as_str))
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        let list = |s: String| serde_json::from_str(&s).unwrap_or_default();
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                Some(ListedItem {
                    kind: MoveKind::parse(r.get("kind"))?,
                    id: r.get("id"),
                    why: list(r.get("why")),
                    notes: list(r.get("notes")),
                    doc: serde_json::from_str(r.get("doc")).ok()?,
                    absent: r.get::<i64, _>("absent") != 0,
                })
            })
            .collect())
    }

    /// What waits for a person: (kind, how many).
    pub async fn move_held_counts(&self) -> DbResult<BTreeMap<String, i64>> {
        Ok(self
            .q("SELECT kind, COUNT(*) AS n FROM move_items WHERE tenant_id = ?1 AND state = 'held' GROUP BY kind")
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| (r.get("kind"), r.get("n")))
            .collect())
    }

    /// The member a moved thing belongs to, if it belongs to one.
    pub async fn move_owner(&self, kind: MoveKind, id: &str) -> DbResult<Option<Option<String>>> {
        Ok(self
            .qs("SELECT owner FROM move_items WHERE tenant_id = ?1 AND kind = ?2 AND id = ?3")
            .bind(kind.as_str())
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }
}
