//! Members, subscriptions and purchases from the customers CSV, with the
//! transactions CSV as a second opinion on renewal dates.

use crate::bundle::Bundle;
use crate::catalog::Catalog;
use crate::csv::{CsvReader, Record};
use crate::dates::{self, DateProblem, OrderEvidence, Resolved, clean_cell, fmt_utc, parse_ts};
use crate::ids::{SourceId, canon_id, stable_id};
use crate::model::*;
use crate::report::{Code, EntitlementTally, Entity, FileReport, MoveReport, Tally};
use chrono::NaiveDate;
use chrono_tz::Tz;
use std::collections::HashMap;
use std::io;

/// Columns of the customers CSV the mover understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum Col {
    CustomerId,
    Email,
    FirstName,
    LastName,
    Name,
    ProductId,
    ProductName,
    Action,
    ActionType,
    Status,
    Frequency,
    Platform,
    CouponCode,
    PromotionCode,
    EventCreatedAt,
    CustomerCreatedAt,
    ExpirationDate,
    MarketingOptIn,
    ProviderCustomerId,
    /// Documented but unused (city, state, country, campaign, referrer, ...).
    Other,
}

const NCOLS: usize = 20;

/// Normalise a header cell: lower case, runs of other characters become `_`.
pub fn norm_header(s: &str) -> String {
    let mut out = String::new();
    for ch in clean_cell(s).chars() {
        if ch.is_alphanumeric() {
            out.extend(ch.to_lowercase());
        } else if !out.ends_with('_') && !out.is_empty() {
            out.push('_');
        }
    }
    out.trim_end_matches('_').to_string()
}

/// Map a customers-file header name to a column.
pub fn customers_col(name: &str) -> Option<Col> {
    Some(match norm_header(name).as_str() {
        "customer_id" | "id" | "user_id" | "customerid" | "customer" | "vhx_id" | "ott_id"
        | "member_id" | "subscriber_id" => Col::CustomerId,
        "email" | "email_address" | "e_mail" | "customer_email" | "user_email" | "mail"
        | "emailaddress" => Col::Email,
        "first_name" | "firstname" | "given_name" | "first" => Col::FirstName,
        "last_name" | "lastname" | "surname" | "family_name" | "last" => Col::LastName,
        "name" | "full_name" | "customer_name" | "fullname" => Col::Name,
        "product_id" | "productid" | "product" => Col::ProductId,
        "product_name" | "productname" | "product_title" | "plan_name" => Col::ProductName,
        "action" => Col::Action,
        "action_type" | "type" | "purchase_type" => Col::ActionType,
        "status" | "subscription_status" | "customer_status" => Col::Status,
        "frequency"
        | "subscription_frequency"
        | "billing_frequency"
        | "interval"
        | "billing_interval"
        | "billing_period"
        | "plan_interval" => Col::Frequency,
        "platform" | "billing_platform" | "source_platform" | "device" => Col::Platform,
        "coupon_code" | "coupon" => Col::CouponCode,
        "promotion_code" | "promo_code" | "promotion" | "promo" => Col::PromotionCode,
        "event_created_at" | "event_date" => Col::EventCreatedAt,
        "customer_created_at"
        | "created_at"
        | "created"
        | "signup_date"
        | "sign_up_date"
        | "joined"
        | "date_joined"
        | "customer_since" => Col::CustomerCreatedAt,
        "expiration_date" | "expires_at" | "expiration" | "expiry_date" | "expiry"
        | "next_charge_date" | "next_billing_date" | "next_payment_date" | "renewal_date"
        | "renews_at" | "next_due_date" | "next_charge" | "next_renewal" | "next_renewal_date"
        | "current_period_end" | "expires" => Col::ExpirationDate,
        "marketing_opt_in" | "marketing_optin" | "opt_in" | "optin" | "marketing"
        | "email_opt_in" | "accepts_marketing" => Col::MarketingOptIn,
        "stripe_customer_id"
        | "stripe_id"
        | "stripe_customer"
        | "provider_customer_id"
        | "payment_customer_id"
        | "stripe_cus_id" => Col::ProviderCustomerId,
        "city" | "state" | "country" | "campaign" | "referrer" | "coupon_code_id"
        | "promotion_id" | "converted_to_paid" | "region" | "postal_code" | "zip" => Col::Other,
        _ => return None,
    })
}

/// Header names too vague to trust when a specific name for the same
/// column is also present.
const VAGUE: [&str; 14] = [
    "id",
    "type",
    "product",
    "created",
    "created_at",
    "user_id",
    "interval",
    "device",
    "promotion",
    "coupon",
    "first",
    "last",
    "mail",
    "customer",
];

/// Columns of the transactions CSV.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TxCol {
    UserId,
    Email,
    ProductId,
    RenewsAt,
    RefundedAt,
}

fn tx_col(name: &str) -> Option<TxCol> {
    Some(match norm_header(name).as_str() {
        "user_id" | "customer_id" | "userid" => TxCol::UserId,
        "user_email" | "email" | "customer_email" => TxCol::Email,
        "product_id" | "productid" => TxCol::ProductId,
        "renews_at" | "renewal_date" | "next_renewal" | "next_charge_date"
        | "next_billing_date" | "current_period_end" => TxCol::RenewsAt,
        "refunded_at" => TxCol::RefundedAt,
        _ => return None,
    })
}

/// Score a header row as a customers header.
pub fn customers_header_score(names: &[String]) -> usize {
    names.iter().filter(|n| customers_col(n).is_some()).count()
}

fn tx_header_score(names: &[String]) -> usize {
    names.iter().filter(|n| tx_col(n).is_some()).count()
}

/// Normalise an email address, or say why it is not one.
///
/// The rule: strip surrounding whitespace, invisible characters, quotes,
/// angle brackets and a `mailto:` prefix, then lower-case. Nothing else:
/// plus-tags and dots are kept.
pub fn normalise_email(raw: &str) -> Result<String, Code> {
    let mut s = clean_cell(raw);
    if s.is_empty() {
        return Err(Code::EmailMissing);
    }
    if let Some(x) = s.strip_prefix('<').and_then(|x| x.strip_suffix('>')) {
        s = clean_cell(x);
    }
    if s.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("mailto:"))
    {
        s = clean_cell(&s[7..]);
    }
    let e = s.to_lowercase();
    let Some((local, domain)) = e.split_once('@') else {
        return Err(Code::EmailInvalid);
    };
    let bad_char = |c: char| {
        c.is_whitespace()
            || c.is_control()
            || matches!(
                c,
                '@' | ',' | ';' | '<' | '>' | '(' | ')' | '[' | ']' | '\\' | '"' | ':'
            )
    };
    if local.is_empty()
        || local.len() > 64
        || e.len() > 254
        || local.chars().any(bad_char)
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
    {
        return Err(Code::EmailInvalid);
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2
        || labels.iter().any(|l| {
            l.is_empty()
                || l.starts_with('-')
                || l.ends_with('-')
                || !l.chars().all(|c| c.is_alphanumeric() || c == '-')
        })
        || labels
            .last()
            .is_some_and(|t| t.len() < 2 || t.chars().all(|c| c.is_ascii_digit()))
    {
        return Err(Code::EmailInvalid);
    }
    Ok(e)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Active,
    Trialing,
    Canceled,
    Expired,
    Paused,
    Comped,
    Refunded,
    PastDue,
    Unknown,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Active => "active",
            Status::Trialing => "trialing",
            Status::Canceled => "canceled",
            Status::Expired => "expired",
            Status::Paused => "paused",
            Status::Comped => "comped",
            Status::Refunded => "refunded",
            Status::PastDue => "past_due",
            Status::Unknown => "unknown",
        }
    }
}

fn parse_status(raw: &str) -> Option<Status> {
    Some(match norm_header(raw).as_str() {
        "enabled" | "active" | "subscribed" | "paid" => Status::Active,
        "free_trial" | "trial" | "trialing" | "in_trial" | "trialling" => Status::Trialing,
        "canceled" | "cancelled" | "canceling" | "cancelling" => Status::Canceled,
        "expired" | "ended" | "lapsed" | "disabled" | "inactive" => Status::Expired,
        "paused" | "on_hold" => Status::Paused,
        "comped" | "free" | "gift" | "gifted" | "complimentary" => Status::Comped,
        "refunded" => Status::Refunded,
        "past_due" | "unpaid" | "delinquent" => Status::PastDue,
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Freq {
    Month,
    Year,
    Custom,
    None,
    Unknown,
}

fn parse_freq(raw: &str) -> Freq {
    match norm_header(raw).as_str() {
        "monthly" | "month" | "1_month" | "per_month" => Freq::Month,
        "yearly" | "annual" | "annually" | "year" | "1_year" | "per_year" => Freq::Year,
        "custom" => Freq::Custom,
        "" | "null" | "none" | "nil" | "n_a" | "na" => Freq::None,
        _ => Freq::Unknown,
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match clean_cell(raw).to_ascii_lowercase().as_str() {
        "true" | "t" | "yes" | "y" | "1" => Some(true),
        "false" | "f" | "no" | "n" | "0" => Some(false),
        _ => None,
    }
}

fn billing_platform(raw: &str) -> Option<&'static str> {
    Some(match norm_header(raw).as_str() {
        "web" | "stripe" | "website" | "browser" | "desktop" => "stripe",
        "ios" | "iphone" | "ipad" | "tvos" | "apple_tv" | "appletv" | "apple" | "itunes"
        | "macos" | "app_store" => "apple",
        "android" | "android_tv" | "androidtv" | "google" | "google_play" | "googleplay" => {
            "google"
        }
        "roku" => "roku",
        "fire_tv" | "firetv" | "amazon" | "amazon_fire_tv" | "kindle" | "amazon_fire" => "amazon",
        _ => return None,
    })
}

fn valid_provider_id(s: &str) -> bool {
    s.strip_prefix("cus_")
        .is_some_and(|r| r.len() >= 6 && r.bytes().all(|b| b.is_ascii_alphanumeric()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Subscription,
    Purchase,
    Rental,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateState {
    Exact(i64),
    /// The problem, the certain calendar date if any, and every calendar
    /// date the cell could mean.
    Problem(DateProblem, Option<NaiveDate>, [Option<NaiveDate>; 2]),
    Missing,
}

struct MemberAcc {
    email: String,
    ids: Vec<String>,
    first: Option<String>,
    last: Option<String>,
    full: Option<String>,
    created: Option<i64>,
    created_on: Option<NaiveDate>,
    created_degraded: bool,
    any_true: bool,
    any_false: bool,
    clean_rows: u32,
    id_conflict: bool,
    name_unreadable: bool,
    field_conflict_reported: bool,
    file: u16,
    line: u64,
}

#[derive(PartialEq, Clone)]
struct SubCore {
    kind: Kind,
    status: Status,
    freq: Freq,
    date: DateState,
    platform: Option<String>,
    provider: Option<String>,
    coupon: Option<String>,
}

struct SubAcc {
    member: u32,
    product: Option<String>,
    product_label: Option<String>,
    core: SubCore,
    flags: Vec<&'static str>,
    conflict: bool,
    damaged: bool,
    date_required: bool,
    file: u16,
    line: u64,
}

#[derive(Default)]
struct TxAgg {
    max_exact: Option<i64>,
    unusable: bool,
    /// For entries found by user id: the email those rows carry, if they
    /// carry one and always the same one.
    email: Option<String>,
    /// Rows under this user id carry different emails.
    emails_differ: bool,
}

/// Settings for reading people.
#[derive(Debug, Clone, Default)]
pub struct PeopleOptions {
    /// Zone for zone-less times in customers files.
    pub customers_naive_tz: Option<Tz>,
    /// Zone for zone-less times in transactions files.
    pub transactions_naive_tz: Option<Tz>,
    /// Export time.
    pub as_of: Option<i64>,
}

/// Accumulates customers and transactions files.
pub struct People {
    tenant: String,
    opts: PeopleOptions,
    files: Vec<String>,
    members: Vec<MemberAcc>,
    by_email: HashMap<String, u32>,
    by_id: HashMap<String, u32>,
    subs: Vec<SubAcc>,
    by_sub: HashMap<(u32, String), u32>,
    tx: HashMap<String, TxAgg>,
    t_members: Tally,
    t_ent: EntitlementTally,
}

struct Columns {
    idx: Vec<Vec<usize>>,
    width: usize,
    /// Per column: nearly all of its cells in this file validate, so a cell
    /// that does not is a sign of a damaged row rather than of a file that
    /// simply writes the column in a way the mover does not know.
    reliable: Vec<bool>,
}

enum Cell<'a> {
    Absent,
    Val(&'a str),
    Conflict,
}

impl Columns {
    /// `map` gives the column of a header name; `exact` says whether the
    /// name is specific. A vague name (`id`, `type`, `created`) is used only
    /// when no specific name maps to the same column: an `id` column next
    /// to `customer_id` is something else.
    fn new(
        header: &[String],
        map: &dyn Fn(&str) -> Option<usize>,
        exact: &dyn Fn(&str) -> bool,
    ) -> Self {
        let mut idx = vec![Vec::new(); NCOLS];
        let mut exact_idx = vec![Vec::new(); NCOLS];
        for (i, h) in header.iter().enumerate() {
            if let Some(c) = map(h) {
                idx[c].push(i);
                if exact(h) {
                    exact_idx[c].push(i);
                }
            }
        }
        for (all, ex) in idx.iter_mut().zip(exact_idx) {
            if !ex.is_empty() {
                *all = ex;
            }
        }
        Columns {
            idx,
            width: header.len(),
            reliable: vec![true; NCOLS],
        }
    }

    fn has(&self, c: usize) -> bool {
        !self.idx[c].is_empty()
    }

    fn get<'a>(&self, c: usize, fields: &'a [String]) -> Cell<'a> {
        let mut found: Option<&'a str> = None;
        let mut any = false;
        for &i in &self.idx[c] {
            let Some(f) = fields.get(i) else { continue };
            any = true;
            let v = clean_cell(f);
            if v.is_empty() {
                continue;
            }
            match found {
                None => found = Some(v),
                Some(prev) if prev == v => {}
                Some(_) => return Cell::Conflict,
            }
        }
        match (any, found) {
            (false, _) => Cell::Absent,
            (true, None) => Cell::Val(""),
            (true, Some(v)) => Cell::Val(v),
        }
    }
}

const DATE_COLS: [Col; 3] = [
    Col::EventCreatedAt,
    Col::CustomerCreatedAt,
    Col::ExpirationDate,
];
/// Columns on which every plausible reading of a damaged row must agree
/// before the row is accepted.
const AGREE: [Col; 16] = [
    Col::CustomerId,
    Col::Email,
    Col::ProductId,
    Col::ProductName,
    Col::Status,
    Col::Frequency,
    Col::ExpirationDate,
    Col::Platform,
    Col::ProviderCustomerId,
    Col::Action,
    Col::ActionType,
    Col::CouponCode,
    Col::PromotionCode,
    Col::MarketingOptIn,
    Col::CustomerCreatedAt,
    Col::EventCreatedAt,
];
const CRITICAL: [Col; 10] = [
    Col::CustomerId,
    Col::Email,
    Col::ProductId,
    Col::Status,
    Col::Frequency,
    Col::ExpirationDate,
    Col::Platform,
    Col::ProviderCustomerId,
    Col::Action,
    Col::ActionType,
];

/// How many typed columns of a row hold a value that cannot belong there.
/// An unreadable email counts double: without it the row is nobody's.
fn faults(cols: &Columns, fields: &[String]) -> u32 {
    let (hard, soft) = faults_by_kind(cols, fields);
    hard + soft
}

/// Faults split in two: `hard`, a value that cannot be of its column's type
/// at all (letters in an id, no date in a date column, no email); `soft`, a
/// word the mover does not know in a column of words (status, frequency),
/// which a real export may well contain.
fn faults_by_kind(cols: &Columns, fields: &[String]) -> (u32, u32) {
    let val = |c: Col| match cols.get(c as usize, fields) {
        Cell::Val(v) => Some(v),
        _ => None,
    };
    let (mut hard, mut soft) = (0, 0);
    match val(Col::Email) {
        Some(v) if normalise_email(v).is_ok() => {}
        _ => hard += 2,
    }
    for c in TYPED {
        if cols.reliable[c as usize]
            && let Some(v) = val(c)
            && cell_invalid(c, v)
        {
            if matches!(c, Col::Status | Col::Frequency) {
                soft += 1;
            } else {
                hard += 1;
            }
        }
    }
    (hard, soft)
}

/// A reading of a damaged row that could be the true one: nothing
/// impossible in it, at most one unknown word.
fn possible(cols: &Columns, fields: &[String]) -> Option<u32> {
    match faults_by_kind(cols, fields) {
        (0, soft) if soft <= 1 => Some(soft),
        _ => None,
    }
}

/// Columns whose cells can be checked against a vocabulary or a format.
const TYPED: [Col; 9] = [
    Col::CustomerId,
    Col::ProductId,
    Col::EventCreatedAt,
    Col::CustomerCreatedAt,
    Col::ExpirationDate,
    Col::Status,
    Col::Frequency,
    Col::MarketingOptIn,
    Col::ProviderCustomerId,
];

/// Whether a (cleaned) cell cannot be a value of its typed column.
fn cell_invalid(c: Col, v: &str) -> bool {
    match c {
        Col::CustomerId | Col::ProductId => matches!(canon_id(v), SourceId::Invalid),
        Col::EventCreatedAt | Col::CustomerCreatedAt | Col::ExpirationDate => {
            !v.is_empty() && parse_ts(v).is_err()
        }
        Col::Status => !v.is_empty() && parse_status(v).is_none(),
        Col::Frequency => parse_freq(v) == Freq::Unknown,
        Col::MarketingOptIn => !v.is_empty() && parse_bool(v).is_none(),
        Col::ProviderCustomerId => !v.is_empty() && !valid_provider_id(v),
        _ => false,
    }
}

fn plausible(cols: &Columns, fields: &[String]) -> bool {
    faults(cols, fields) == 0
}

/// Faults in the typed columns other than the email (a row without a usable
/// email is refused later in any case).
fn faults_beside_email(cols: &Columns, fields: &[String]) -> u32 {
    let email_ok = matches!(
        cols.get(Col::Email as usize, fields),
        Cell::Val(v) if normalise_email(v).is_ok()
    );
    faults(cols, fields) - if email_ok { 0 } else { 2 }
}

/// The most unquoted delimiters one field is taken to have held.
const MAX_SPLIT: usize = 8;

/// Read `extra + 1` neighbouring fields starting at `i` as one field that
/// held unquoted delimiters. `None` when that cannot be what happened:
/// a quoted field has certain boundaries, and a split field is ordinary
/// text, so none of its pieces is empty, a timestamp, an email address or
/// a word that belongs in a typed column (`true`, `enabled`, `monthly`,
/// `web`).
fn rejoin_at(
    fields: &[String],
    quoted: &[bool],
    i: usize,
    extra: usize,
    delim: char,
) -> Option<Vec<String>> {
    let pieces = fields.get(i..=i + extra)?;
    if quoted.get(i..=i + extra)?.iter().any(|q| *q) {
        return None;
    }
    if pieces.iter().any(|p| {
        let c = clean_cell(p);
        c.is_empty()
            || parse_ts(c).is_ok()
            || normalise_email(c).is_ok()
            || parse_bool(c).is_some()
            || parse_status(c).is_some()
            || !matches!(parse_freq(c), Freq::Unknown | Freq::None)
            || billing_platform(c).is_some()
    }) {
        return None;
    }
    let mut f: Vec<String> = fields[..i].to_vec();
    f.push(pieces.join(&delim.to_string()));
    f.extend_from_slice(&fields[i + extra + 1..]);
    Some(f)
}

/// Width of a header without the empty cells a spreadsheet adds at the end.
fn header_width(fields: &[String]) -> usize {
    fields
        .iter()
        .rposition(|f| !clean_cell(f).is_empty())
        .map_or(fields.len().min(1), |i| i + 1)
}

/// Find the header: the first of the first ten records that satisfies
/// `ok`. Returns the header (the first record if none satisfies it) and the
/// records before it.
fn find_header<R: io::Read>(
    rd: &mut CsvReader<R>,
    ok: &dyn Fn(&[String]) -> bool,
) -> io::Result<(Option<Record>, Vec<Record>, bool)> {
    let mut before: Vec<Record> = Vec::new();
    for _ in 0..10 {
        let Some(rec) = rd.next_record()? else { break };
        if ok(&rec.fields) {
            return Ok((Some(rec), before, true));
        }
        before.push(rec);
    }
    if before.is_empty() {
        return Ok((None, before, false));
    }
    let first = before.remove(0);
    Ok((Some(first), before, false))
}

fn customers_header_ok(fields: &[String]) -> bool {
    fields.iter().any(|f| customers_col(f) == Some(Col::Email))
        && customers_header_score(fields) >= 2
}

fn tx_header_ok(fields: &[String]) -> bool {
    let has = |c: TxCol| fields.iter().any(|f| tx_col(f) == Some(c));
    has(TxCol::ProductId) && has(TxCol::RenewsAt) && (has(TxCol::UserId) || has(TxCol::Email))
}

/// What a delimited file looks like from its header: `customers`,
/// `transactions` or `unknown`.
pub fn sniff_csv(bundle: &dyn Bundle, name: &str) -> io::Result<&'static str> {
    let score = |f: &[String]| customers_header_score(f).max(tx_header_score(f));
    let mut rd = CsvReader::new(bundle.open(name)?, &score)?;
    for _ in 0..10 {
        let Some(rec) = rd.next_record()? else { break };
        let names: Vec<String> = rec.fields.iter().map(|f| norm_header(f)).collect();
        let has = |n: &str| names.iter().any(|x| x == n);
        // Columns only a list of charges has.
        let charges = has("renews_at") || has("refunded_at") || has("amount") || has("site_id");
        let tx = tx_header_ok(&rec.fields);
        let people = customers_header_ok(&rec.fields);
        if tx && (charges || !people) {
            return Ok("transactions");
        }
        if people {
            return Ok("customers");
        }
    }
    Ok("unknown")
}

struct Rows<R: io::Read> {
    rd: CsvReader<R>,
    peeked: Option<Record>,
}

impl<R: io::Read> Rows<R> {
    fn next(&mut self) -> io::Result<Option<Record>> {
        if let Some(r) = self.peeked.take() {
            return Ok(Some(r));
        }
        self.rd.next_record()
    }
    fn peek(&mut self) -> io::Result<Option<&Record>> {
        if self.peeked.is_none() {
            self.peeked = self.rd.next_record()?;
        }
        Ok(self.peeked.as_ref())
    }
}

/// What is fixed about a file while its rows are read.
#[derive(Clone, Copy)]
struct RowCtx<'a> {
    cols: &'a Columns,
    width: usize,
    padding: &'a [usize],
    delim: char,
    name: &'a str,
}

/// Outcome of putting a row's fields back under their columns.
struct Repair {
    damaged: Option<Code>,
    name_unreadable: bool,
    not_moved: bool,
}

/// Put a row's fields back under their columns: padding, a field split by
/// an unquoted delimiter, a row split by an unquoted line break. Used by
/// the evidence pass and the main pass alike, so that both read the same
/// cells.
fn repair_row<R: io::Read>(
    rec: &mut Record,
    rows: &mut Rows<R>,
    cx: &RowCtx<'_>,
    rep: &mut MoveReport,
    trailing: &mut u64,
) -> io::Result<Repair> {
    let RowCtx {
        cols,
        width,
        padding,
        delim,
        name,
    } = *cx;
    let mut damaged: Option<Code> = None;
    let mut name_unreadable = false;
    // Field count repairs.
    if rec.fields.len() > width {
        // A file that pads its rows with empty fields (decided from
        // the file as a whole): the padding comes off first.
        let n = rec.fields.len();
        let habit = padding.iter().rev().copied().find(|&k| {
            n >= width + k && rec.fields[n - k..].iter().all(|f| clean_cell(f).is_empty())
        });
        if let Some(k) = habit {
            let trim_faults = if n - k == width {
                faults_beside_email(cols, &rec.fields[..width])
            } else {
                0
            };
            // If the padded reading leaves typed columns holding
            // values that cannot be theirs, the row may instead be
            // one whose extra fields come from an unquoted
            // delimiter; that is looked at below.
            let rejoinable = trim_faults > 0
                && n - width <= MAX_SPLIT
                && (0..width).any(|i| {
                    rejoin_at(&rec.fields, &rec.quoted, i, n - width, delim)
                        .is_some_and(|f| possible(cols, &f).is_some())
                });
            // One odd value in a padded row is an odd value. Several,
            // or one together with another possible reading, and the
            // row is not trusted.
            if !rejoinable || trim_faults == 1 {
                rec.fields.truncate(n - k);
                rec.quoted.truncate(n - k);
                *trailing += 1;
                if trim_faults >= 2 || rejoinable {
                    damaged = Some(Code::RowMisaligned);
                    rep.add(
                        Entity::Row,
                        Code::RowMisaligned,
                        None,
                        Some(name),
                        Some(rec.line_start),
                        None,
                        "",
                    );
                }
            }
        }
    }
    if rec.fields.len() > width {
        // Every reading of the row that keeps the typed columns
        // valid: "the extra fields are empty padding" and "one field
        // held unquoted delimiters" at each possible position.
        let extra = rec.fields.len() - width;
        // A reading with one odd value is still a reading (a real row may
        // hold one odd value); it must not be left out, or a wrong reading
        // that happens to validate would stand alone.
        let mut cands: Vec<(bool, Vec<String>)> = Vec::new();
        let mut scored: Vec<(u32, bool, Vec<String>)> = Vec::new();
        // The extra fields are `p` empty padding fields at the end plus
        // `extra - p` unquoted delimiters inside one field, for every `p`
        // the row allows.
        let n_fields = rec.fields.len();
        // A row far wider than the header is not a row with a split field;
        // only "all of it is padding" is considered then.
        for p in 0..=extra {
            if p > 0 && !clean_cell(&rec.fields[n_fields - p]).is_empty() {
                break;
            }
            if extra - p > MAX_SPLIT {
                continue;
            }
            let kept = n_fields - p;
            if p == extra {
                let f: Vec<String> = rec.fields[..width].to_vec();
                if let Some(n) = possible(cols, &f) {
                    scored.push((n, true, f));
                }
                continue;
            }
            let quoted = rec.quoted.get(..kept).unwrap_or(&[]);
            for i in 0..width {
                if let Some(f) = rejoin_at(&rec.fields[..kept], quoted, i, extra - p, delim)
                    && let Some(n) = possible(cols, &f)
                {
                    scored.push((n, false, f));
                }
            }
        }
        // The reading with the fewest odd values is the one used, if all agree.
        scored.sort_by_key(|(n, _, _)| *n);
        for (_, padding, f) in scored {
            cands.push((padding, f));
        }
        let same = |set: &[Col]| {
            set.iter().all(|c| {
                let get = |f: &[String]| match cols.get(*c as usize, f) {
                    Cell::Val(v) => Some(v.to_string()),
                    _ => None,
                };
                let first = get(&cands[0].1);
                cands.iter().all(|cand| get(&cand.1) == first)
            })
        };
        if !cands.is_empty() && same(&AGREE) {
            if !same(&[Col::FirstName, Col::LastName, Col::Name]) {
                name_unreadable = true;
            }
            let (padding, f) = cands.swap_remove(0);
            rec.fields = f;
            if padding && !name_unreadable {
                *trailing += 1;
            } else {
                rep.add(
                    Entity::Row,
                    Code::RowFieldsRejoined,
                    None,
                    Some(name),
                    Some(rec.line_start),
                    None,
                    if name_unreadable {
                        "the split field is a name or other free text; names left empty"
                    } else {
                        ""
                    },
                );
            }
        } else if !cands.is_empty() && same(&[Col::Email]) {
            // Several readings, one email address: the member is
            // kept by that address, everything else the row says is
            // set aside and flagged.
            let differing: Vec<Col> = AGREE
                .iter()
                .chain([Col::FirstName, Col::LastName, Col::Name].iter())
                .copied()
                .filter(|c| !same(&[*c]))
                .collect();
            let (_, mut f) = cands.swap_remove(0);
            for c in differing {
                for &i in &cols.idx[c as usize] {
                    if let Some(cell) = f.get_mut(i) {
                        cell.clear();
                    }
                }
            }
            rec.fields = f;
            damaged = Some(Code::RowAmbiguous);
            rep.add(
                Entity::Row,
                Code::RowAmbiguous,
                None,
                Some(name),
                Some(rec.line_start),
                None,
                "",
            );
        } else {
            rep.add(
                Entity::Row,
                Code::RowTooManyFields,
                None,
                Some(name),
                Some(rec.line_start),
                None,
                format!("{} fields, header has {width}", rec.fields.len()),
            );
            return Ok(Repair {
                damaged,
                name_unreadable,
                not_moved: true,
            });
        }
    } else if rec.fields.len() < width {
        let n = rec.fields.len();
        let mut joined = false;
        if n >= 2
            && !rec.no_final_newline
            && let Some(next) = rows.peek()?
            && next.fields.len() >= 2
            && (n + next.fields.len() - 1 == width
                || padding
                    .iter()
                    .any(|k| n + next.fields.len() - 1 == width + k))
        {
            let mut f = rec.fields.clone();
            let last = f.len() - 1;
            f[last] = format!("{}\n{}", f[last], next.fields[0]);
            f.extend_from_slice(&next.fields[1..]);
            // The file's habitual padding, at the end of the second line.
            let padded = f.len() > width && f[width..].iter().all(|x| clean_cell(x).is_empty());
            if padded {
                f.truncate(width);
            }
            if f.len() == width && plausible(cols, &f) {
                let next = rows.next()?.unwrap_or_default();
                rec.fields = f;
                rec.line_end = next.line_end;
                rec.no_final_newline = next.no_final_newline;
                rec.last_field_closed = next.last_field_closed;
                rec.stray_quote |= next.stray_quote;
                rec.non_utf8 |= next.non_utf8;
                joined = true;
                rep.add(
                    Entity::Row,
                    Code::RowLinesRejoined,
                    None,
                    Some(name),
                    Some(rec.line_start),
                    None,
                    "",
                );
            }
        }
        if !joined {
            damaged = Some(Code::RowTooFewFields);
            rep.add(
                Entity::Row,
                Code::RowTooFewFields,
                None,
                Some(name),
                Some(rec.line_start),
                None,
                format!("{n} fields, header has {width}"),
            );
        }
    }
    // Whatever the field count says: a row in which several typed columns
    // hold values that cannot be theirs has slipped sideways.
    if damaged.is_none() && faults_beside_email(cols, &rec.fields) >= 2 {
        damaged = Some(Code::RowMisaligned);
        rep.add(
            Entity::Row,
            Code::RowMisaligned,
            None,
            Some(name),
            Some(rec.line_start),
            None,
            "",
        );
    }
    Ok(Repair {
        damaged,
        name_unreadable,
        not_moved: false,
    })
}

fn delim_name(d: u8) -> String {
    match d {
        b',' => "comma".into(),
        b';' => "semicolon".into(),
        b'\t' => "tab".into(),
        b'|' => "pipe".into(),
        other => format!("0x{other:02x}"),
    }
}

impl People {
    /// New, for a tenant.
    pub fn new(tenant: &str, opts: PeopleOptions) -> Self {
        People {
            tenant: tenant.to_string(),
            opts,
            files: Vec::new(),
            members: Vec::new(),
            by_email: HashMap::new(),
            by_id: HashMap::new(),
            subs: Vec::new(),
            by_sub: HashMap::new(),
            tx: HashMap::new(),
            t_members: Tally::default(),
            t_ent: EntitlementTally::default(),
        }
    }

    /// First pass over a file: collect day/month evidence from date columns.
    fn evidence(
        bundle: &dyn Bundle,
        name: &str,
        score: &dyn Fn(&[String]) -> usize,
        date_idx: &dyn Fn(&[String]) -> Vec<usize>,
        header_ok: &dyn Fn(&[String]) -> bool,
    ) -> io::Result<(OrderEvidence, Vec<usize>, Vec<usize>)> {
        let mut rd = CsvReader::new(bundle.open(name)?, score)?;
        let mut ev = OrderEvidence::default();
        let mut pad: std::collections::BTreeMap<usize, u64> = std::collections::BTreeMap::new();
        let mut n_rows = 0u64;
        let (Some(header), _, _) = find_header(&mut rd, header_ok)? else {
            return Ok((ev, Vec::new(), Vec::new()));
        };
        let width = header_width(&header.fields);
        rd.set_expected(width);
        let idx = date_idx(&header.fields[..width]);
        while let Some(rec) = rd.next_record()? {
            n_rows += 1;
            if rec.fields.len() != width {
                if rec.fields.len() > width
                    && rec.fields[width..].iter().all(|f| clean_cell(f).is_empty())
                {
                    *pad.entry(rec.fields.len() - width).or_insert(0) += 1;
                }
                continue;
            }
            for &i in &idx {
                if let Ok(p) = parse_ts(&rec.fields[i]) {
                    ev.add(&p);
                }
            }
        }
        // Padding widths that are a habit of the file, not an accident of a
        // few rows: at least a third of the rows, and at least three.
        let systematic = pad
            .iter()
            .filter(|(_, n)| **n >= 3 && **n * 3 >= n_rows)
            .map(|(k, _)| *k)
            .collect();
        // Widths that most rows carry.
        let strong = pad
            .iter()
            .filter(|(_, n)| **n >= 3 && **n * 2 > n_rows)
            .map(|(k, _)| *k)
            .collect();
        Ok((ev, systematic, strong))
    }

    /// Which typed columns of a customers file are reliable: at most a
    /// tenth of their non-empty cells (and at least one is always allowed)
    /// fail validation. Read from rows of the header's width, with or
    /// without empty padding.
    fn customers_reliability(
        bundle: &dyn Bundle,
        name: &str,
        padding: &[usize],
    ) -> io::Result<Vec<bool>> {
        let mut reliable = vec![true; NCOLS];
        let mut rd = CsvReader::new(bundle.open(name)?, &customers_header_score)?;
        let (Some(mut header), _, _) = find_header(&mut rd, &customers_header_ok)? else {
            return Ok(reliable);
        };
        let width = header_width(&header.fields);
        header.fields.truncate(width);
        rd.set_expected(width);
        let cols = Columns::new(
            &header.fields,
            &|h| customers_col(h).map(|c| c as usize),
            &|h| !VAGUE.contains(&norm_header(h).as_str()),
        );
        let mut seen = [0u64; NCOLS];
        let mut bad = [0u64; NCOLS];
        while let Some(rec) = rd.next_record()? {
            let n = rec.fields.len();
            let padded = n > width
                && padding.contains(&(n - width))
                && rec.fields[width..].iter().all(|f| clean_cell(f).is_empty());
            if n != width && !padded {
                continue;
            }
            for c in TYPED {
                if let Cell::Val(v) = cols.get(c as usize, &rec.fields[..width])
                    && !v.is_empty()
                {
                    seen[c as usize] += 1;
                    if cell_invalid(c, v) {
                        bad[c as usize] += 1;
                    }
                }
            }
        }
        for c in TYPED {
            let i = c as usize;
            reliable[i] = bad[i] <= (seen[i] / 10).max(1);
        }
        Ok(reliable)
    }

    /// Day/month evidence of a customers file, from every date cell of
    /// every row the main pass will accept, read the way it will read it.
    fn customers_evidence(
        bundle: &dyn Bundle,
        name: &str,
        padding: &[usize],
        reliable: &[bool],
    ) -> io::Result<OrderEvidence> {
        let mut ev = OrderEvidence::default();
        let rd = CsvReader::new(bundle.open(name)?, &customers_header_score)?;
        let mut rows = Rows { rd, peeked: None };
        let (Some(mut header), _, _) = find_header(&mut rows.rd, &customers_header_ok)? else {
            return Ok(ev);
        };
        let width = header_width(&header.fields);
        header.fields.truncate(width);
        rows.rd.set_expected(width);
        let mut cols = Columns::new(
            &header.fields,
            &|h| customers_col(h).map(|c| c as usize),
            &|h| !VAGUE.contains(&norm_header(h).as_str()),
        );
        cols.reliable = reliable.to_vec();
        if !cols.has(Col::Email as usize) {
            return Ok(ev);
        }
        let header_norm: Vec<String> = header.fields.iter().map(|h| norm_header(h)).collect();
        let cx = RowCtx {
            cols: &cols,
            width,
            padding,
            delim: rows.rd.delimiter() as char,
            name,
        };
        let mut silent = MoveReport {
            quiet: true,
            ..Default::default()
        };
        let mut trailing = 0u64;
        while let Some(mut rec) = rows.next()? {
            if rec.fields.len() == width
                && rec
                    .fields
                    .iter()
                    .zip(&header_norm)
                    .all(|(f, h)| norm_header(f) == *h)
            {
                continue;
            }
            if repair_row(&mut rec, &mut rows, &cx, &mut silent, &mut trailing)?.not_moved {
                continue;
            }
            for c in DATE_COLS {
                for &i in &cols.idx[c as usize] {
                    if let Some(p) = rec.fields.get(i).and_then(|f| parse_ts(f).ok()) {
                        ev.add(&p);
                    }
                }
            }
        }
        Ok(ev)
    }

    /// Read a transactions file.
    pub fn read_transactions(
        &mut self,
        bundle: &dyn Bundle,
        name: &str,
        rep: &mut MoveReport,
    ) -> io::Result<()> {
        let (ev, _, _) = Self::evidence(
            bundle,
            name,
            &tx_header_score,
            &|h| {
                h.iter()
                    .enumerate()
                    .filter(|(_, n)| matches!(tx_col(n), Some(TxCol::RenewsAt | TxCol::RefundedAt)))
                    .map(|(i, _)| i)
                    .collect()
            },
            &tx_header_ok,
        )?;
        let mut rd = CsvReader::new(bundle.open(name)?, &tx_header_score)?;
        let mut fr = FileReport {
            name: name.to_string(),
            kind: "transactions".into(),
            date_order: ev.describe(),
            ..Default::default()
        };
        let (Some(header), _, _) = find_header(&mut rd, &tx_header_ok)? else {
            rep.files.push(fr);
            return Ok(());
        };
        let width = header.fields.len();
        rd.set_expected(width);
        let cols = Columns::new(&header.fields, &|h| tx_col(h).map(|c| c as usize), &|h| {
            !VAGUE.contains(&norm_header(h).as_str())
        });
        let usable = cols.has(TxCol::ProductId as usize)
            && cols.has(TxCol::RenewsAt as usize)
            && (cols.has(TxCol::UserId as usize) || cols.has(TxCol::Email as usize));
        if !usable {
            rep.add(
                Entity::File,
                Code::FileNoHeader,
                None,
                Some(name),
                Some(header.line_start),
                None,
                "transactions file lacks user, product or renews_at columns; not used",
            );
        }
        if ev.describe().is_some() {
            rep.add(
                Entity::File,
                Code::FileDateOrder,
                None,
                Some(name),
                None,
                None,
                fr.date_order.clone().unwrap_or_default(),
            );
        }
        let mut naive_seen = 0u64;
        let mut bad_rows = 0u64;
        while let Some(rec) = rd.next_record()? {
            fr.rows += 1;
            if !usable {
                continue;
            }
            let get = |c: TxCol| match cols.get(c as usize, &rec.fields) {
                Cell::Val(v) => v,
                _ => "",
            };
            let damaged = rec.fields.len() != cols.width
                || rec.stray_quote
                || rec.unterminated
                || (rec.no_final_newline && !rec.last_field_closed);
            let pid = canon_id(get(TxCol::ProductId));
            let mut keys: Vec<String> = Vec::new();
            if let SourceId::Ok(pid) = &pid {
                if let SourceId::Ok(uid) = canon_id(get(TxCol::UserId)) {
                    keys.push(format!("i:{uid}|{pid}"));
                }
                if let Ok(em) = normalise_email(get(TxCol::Email)) {
                    keys.push(format!("e:{em}|{pid}"));
                }
            }
            let renews = get(TxCol::RenewsAt);
            if renews.is_empty() && !damaged {
                continue;
            }
            if keys.is_empty() {
                bad_rows += 1;
                continue;
            }
            if !get(TxCol::RefundedAt).is_empty() && !damaged {
                continue;
            }
            let r = if damaged {
                Resolved::Problem(DateProblem::Unparseable, None)
            } else {
                dates::resolve_in(renews, &ev, self.opts.transactions_naive_tz)
            };
            if let Ok(p) = parse_ts(renews)
                && p.zone == dates::Zone::Naive
            {
                naive_seen += 1;
            }
            let row_email = normalise_email(get(TxCol::Email)).ok();
            for k in keys {
                let by_id = k.starts_with("i:");
                let agg = self.tx.entry(k).or_default();
                if by_id && let Some(e) = &row_email {
                    match &agg.email {
                        None => agg.email = Some(e.clone()),
                        Some(prev) if prev == e => {}
                        Some(_) => agg.emails_differ = true,
                    }
                }
                match r {
                    Resolved::Exact(t) => {
                        agg.max_exact = Some(agg.max_exact.map_or(t, |m| m.max(t)))
                    }
                    Resolved::Problem(..) => agg.unusable = true,
                }
            }
            if r.exact().is_none() {
                bad_rows += 1;
            }
        }
        if bad_rows > 0 {
            rep.add(
                Entity::File,
                Code::TxRowUnusable,
                None,
                Some(name),
                None,
                None,
                format!("{bad_rows} rows"),
            );
        }
        if naive_seen > 0 {
            let (code, detail) = match self.opts.transactions_naive_tz {
                Some(tz) => (
                    Code::NaiveZoneApplied,
                    format!("{naive_seen} values read as {tz}"),
                ),
                None => (
                    Code::NaiveZoneMissing,
                    format!("{naive_seen} values; give --transactions-naive-tz"),
                ),
            };
            rep.add(Entity::File, code, None, Some(name), None, None, detail);
        }
        let st = rd.stats();
        fr.encoding = Some(rd.encoding().name().into());
        fr.delimiter = Some(delim_name(rd.delimiter()));
        fr.physical_lines = st.physical_lines;
        fr.blank_lines = st.blank_lines;
        rep.files.push(fr);
        Ok(())
    }

    /// Read a customers file.
    pub fn read_customers(
        &mut self,
        bundle: &dyn Bundle,
        name: &str,
        catalog: &mut Catalog,
        rep: &mut MoveReport,
    ) -> io::Result<()> {
        let (_, padding, strong_padding) = Self::evidence(
            bundle,
            name,
            &customers_header_score,
            &|h| {
                h.iter()
                    .enumerate()
                    .filter(|(_, n)| customers_col(n).is_some_and(|c| DATE_COLS.contains(&c)))
                    .map(|(i, _)| i)
                    .collect()
            },
            &customers_header_ok,
        )?;
        // Day/month evidence comes from exactly the cells the main pass will
        // read: the same header, the same row repairs.
        // Reliability of the typed columns is judged on rows of the header's
        // width, and on padded rows only where most of the file is padded.
        let reliable = Self::customers_reliability(bundle, name, &strong_padding)?;
        let ev = Self::customers_evidence(bundle, name, &padding, &reliable)?;
        let rd = CsvReader::new(bundle.open(name)?, &customers_header_score)?;
        let mut rows = Rows { rd, peeked: None };
        let file_no = self.files.len() as u16;
        self.files.push(name.to_string());
        let mut fr = FileReport {
            name: name.to_string(),
            kind: "customers".into(),
            date_order: ev.describe(),
            ..Default::default()
        };
        let finish =
            |rows: &Rows<Box<dyn io::Read + '_>>, mut fr: FileReport, rep: &mut MoveReport| {
                let st = rows.rd.stats();
                fr.encoding = Some(rows.rd.encoding().name().into());
                fr.delimiter = Some(delim_name(rows.rd.delimiter()));
                fr.physical_lines = st.physical_lines;
                fr.blank_lines = st.blank_lines;
                if rows.rd.encoding() != crate::csv::Encoding::Utf8 {
                    rep.add(
                        Entity::File,
                        Code::FileEncoding,
                        None,
                        Some(&fr.name),
                        None,
                        None,
                        rows.rd.encoding().name(),
                    );
                }
                if rows.rd.delimiter() != b',' {
                    rep.add(
                        Entity::File,
                        Code::FileDelimiter,
                        None,
                        Some(&fr.name),
                        None,
                        None,
                        delim_name(rows.rd.delimiter()),
                    );
                }
                rep.files.push(fr);
            };
        let (Some(header), before, found) = find_header(&mut rows.rd, &customers_header_ok)? else {
            finish(&rows, fr, rep);
            return Ok(());
        };
        // Lines above the header (a title, a note) carry no customer.
        let mut unread_before = before.len() as u64;
        if found {
            unread_before = 0;
            for b in &before {
                rep.add(
                    Entity::Row,
                    Code::PreambleSkipped,
                    None,
                    Some(name),
                    Some(b.line_start),
                    None,
                    b.fields.join(" "),
                );
            }
        }
        let mut header = header;
        let width = header_width(&header.fields);
        header.fields.truncate(width);
        rows.rd.set_expected(width);
        let mut cols = Columns::new(
            &header.fields,
            &|h| customers_col(h).map(|c| c as usize),
            &|h| !VAGUE.contains(&norm_header(h).as_str()),
        );
        cols.reliable = reliable;
        let header_norm: Vec<String> = header.fields.iter().map(|h| norm_header(h)).collect();
        if !cols.has(Col::Email as usize) {
            rep.add(
                Entity::File,
                Code::FileNoHeader,
                None,
                Some(name),
                Some(header.line_start),
                None,
                header.fields.join("|"),
            );
            // The first row may itself be data; count it and every other row.
            let mut n = 1u64 + unread_before;
            while rows.next()?.is_some() {
                n += 1;
            }
            fr.rows = n;
            self.t_members.input += n;
            self.t_members.not_moved += n;
            self.t_ent.input_rows += n;
            self.t_ent.not_moved += n;
            finish(&rows, fr, rep);
            return Ok(());
        }
        // Column-level notes.
        for (c, label) in [
            (Col::CustomerId, "customer_id"),
            (Col::ProductId, "product_id"),
            (Col::Status, "status"),
            (Col::Frequency, "frequency"),
            (Col::ExpirationDate, "expiration_date"),
            (Col::Platform, "platform"),
            (Col::MarketingOptIn, "marketing_opt_in"),
            (Col::CustomerCreatedAt, "customer_created_at"),
        ] {
            if !cols.has(c as usize) {
                rep.add(
                    Entity::File,
                    Code::ColumnMissing,
                    None,
                    Some(name),
                    None,
                    None,
                    label,
                );
            }
        }
        for (ci, v) in cols.idx.iter().enumerate() {
            if v.len() > 1 && ci != Col::Other as usize {
                rep.add(
                    Entity::File,
                    Code::ColumnDuplicated,
                    None,
                    Some(name),
                    None,
                    None,
                    header.fields[v[0]].clone(),
                );
            }
        }
        let unknown: Vec<&str> = header
            .fields
            .iter()
            .filter(|h| customers_col(h).is_none() && !clean_cell(h).is_empty())
            .map(|h| h.as_str())
            .collect();
        if !unknown.is_empty() {
            rep.add(
                Entity::File,
                Code::ColumnUnknown,
                None,
                Some(name),
                None,
                None,
                unknown.join(", "),
            );
        }
        if ev.describe().is_some() {
            rep.add(
                Entity::File,
                Code::FileDateOrder,
                None,
                Some(name),
                None,
                None,
                fr.date_order.clone().unwrap_or_default(),
            );
        }
        let delim = rows.rd.delimiter() as char;
        let mut trailing = 0u64;
        let mut repeated_headers = 0u64;
        let mut naive_dates = 0u64;
        let mut degraded_created = 0u64;
        let cx = RowCtx {
            cols: &cols,
            width,
            padding: &padding,
            delim,
            name,
        };
        while let Some(mut rec) = rows.next()? {
            // A repeated header row.
            if rec.fields.len() == width
                && rec
                    .fields
                    .iter()
                    .zip(&header_norm)
                    .all(|(f, h)| norm_header(f) == *h)
            {
                repeated_headers += 1;
                continue;
            }
            fr.rows += 1;
            self.t_members.input += 1;
            self.t_ent.input_rows += 1;
            let fix = repair_row(&mut rec, &mut rows, &cx, rep, &mut trailing)?;
            if fix.not_moved {
                self.t_members.not_moved += 1;
                self.t_ent.not_moved += 1;
                continue;
            }
            let mut damaged = fix.damaged;
            let name_unreadable = fix.name_unreadable;
            if rec.stray_quote || rec.unterminated {
                damaged = Some(Code::RowStrayQuote);
                rep.add(
                    Entity::Row,
                    Code::RowStrayQuote,
                    None,
                    Some(name),
                    Some(rec.line_start),
                    None,
                    "",
                );
            }
            if rec.no_final_newline {
                // The file stops without a line break. The last row is
                // taken as whole only if its last field is visibly complete
                // (closed quotes, or a full true/false) and nothing in the
                // row is off.
                let last_complete = rec.last_field_closed
                    || rec.fields.last().is_some_and(|f| {
                        parse_bool(f).is_some() && !f.trim().is_empty() && clean_cell(f).len() >= 4
                    });
                let whole =
                    last_complete && rec.fields.len() == width && faults(&cols, &rec.fields) == 0;
                if !whole {
                    damaged = Some(Code::RowTruncated);
                    rep.add(
                        Entity::Row,
                        Code::RowTruncated,
                        None,
                        Some(name),
                        Some(rec.line_start),
                        None,
                        "",
                    );
                }
            }
            if rec.non_utf8 {
                rep.add(
                    Entity::Row,
                    Code::RowNonUtf8,
                    None,
                    Some(name),
                    Some(rec.line_start),
                    None,
                    "",
                );
            }
            let fields = &rec.fields;
            let line = rec.line_start;
            let mut conflict_cols = false;
            let mut val = |c: Col| -> &str {
                match cols.get(c as usize, fields) {
                    Cell::Val(v) => v,
                    Cell::Absent => "",
                    Cell::Conflict => {
                        if CRITICAL.contains(&c) {
                            conflict_cols = true;
                        }
                        ""
                    }
                }
            };
            // --- member ---
            let email = match normalise_email(val(Col::Email)) {
                Ok(e) => e,
                Err(code) => {
                    self.t_members.not_moved += 1;
                    self.t_ent.not_moved += 1;
                    let shown = val(Col::Email).to_string();
                    rep.add(Entity::Row, code, None, Some(name), Some(line), None, shown);
                    continue;
                }
            };
            let cid_raw = val(Col::CustomerId).to_string();
            let cid = canon_id(&cid_raw);
            let first = val(Col::FirstName).to_string();
            let last = val(Col::LastName).to_string();
            let full = val(Col::Name).to_string();
            let created_raw = val(Col::CustomerCreatedAt).to_string();
            let opt_raw = val(Col::MarketingOptIn).to_string();
            let pid_raw = val(Col::ProductId).to_string();
            let pname = val(Col::ProductName).to_string();
            let action = format!("{} {}", val(Col::Action), val(Col::ActionType)).to_lowercase();
            let status_raw = val(Col::Status).to_string();
            let freq_raw = val(Col::Frequency).to_string();
            let exp_raw = val(Col::ExpirationDate).to_string();
            let platform_raw = val(Col::Platform).to_string();
            let provider_raw = val(Col::ProviderCustomerId).to_string();
            let promo = val(Col::PromotionCode).to_string();
            let coupon = val(Col::CouponCode).to_string();
            if conflict_cols {
                damaged = Some(Code::RowColumnsDisagree);
                rep.add(
                    Entity::Row,
                    Code::RowColumnsDisagree,
                    None,
                    Some(name),
                    Some(line),
                    Some(&email),
                    "",
                );
            }
            let (mut first, mut last) = (first, last);
            let full = if name_unreadable || damaged.is_some() {
                String::new()
            } else {
                full
            };
            if name_unreadable {
                first.clear();
                last.clear();
            }
            let created = if created_raw.is_empty() {
                Resolved::Problem(DateProblem::Empty, None)
            } else {
                dates::resolve_in(&created_raw, &ev, self.opts.customers_naive_tz)
            };
            let midx = match self.by_email.get(&email) {
                Some(&i) => {
                    self.t_members.merged += 1;
                    i
                }
                None => {
                    let i = self.members.len() as u32;
                    self.members.push(MemberAcc {
                        email: email.clone(),
                        ids: Vec::new(),
                        first: None,
                        last: None,
                        full: None,
                        created: None,
                        created_on: None,
                        created_degraded: false,
                        any_true: false,
                        any_false: false,
                        clean_rows: 0,
                        id_conflict: false,
                        name_unreadable: false,
                        field_conflict_reported: false,
                        file: file_no,
                        line,
                    });
                    self.by_email.insert(email.clone(), i);
                    i
                }
            };
            // Customer id bookkeeping. A damaged row contributes nothing but
            // the fact that this address appears.
            let cid = if damaged.is_some() {
                SourceId::Empty
            } else {
                cid
            };
            if damaged.is_some() {
                first.clear();
                last.clear();
            }
            let opt_raw = if damaged.is_some() {
                String::new()
            } else {
                opt_raw
            };
            let created = if damaged.is_some() {
                Resolved::Problem(DateProblem::Empty, None)
            } else {
                created
            };
            match &cid {
                SourceId::Ok(id) => {
                    match self.by_id.get(id) {
                        Some(&other) if other != midx => {
                            for m in [other, midx] {
                                self.members[m as usize].id_conflict = true;
                            }
                            rep.add(
                                Entity::Member,
                                Code::CustomerIdConflict,
                                None,
                                Some(name),
                                Some(line),
                                Some(&email),
                                format!(
                                    "customer id {id} also belongs to {}",
                                    self.members[other as usize].email
                                ),
                            );
                        }
                        Some(_) => {}
                        None => {
                            self.by_id.insert(id.clone(), midx);
                        }
                    }
                    let m = &mut self.members[midx as usize];
                    if !m.ids.contains(id) {
                        if !m.ids.is_empty() {
                            rep.add(
                                Entity::Member,
                                Code::MemberMerged,
                                None,
                                Some(name),
                                Some(line),
                                Some(&email),
                                format!("customer ids {} and {id}", m.ids.join(", ")),
                            );
                        }
                        m.ids.push(id.clone());
                    }
                }
                other => {
                    if cols.has(Col::CustomerId as usize) && damaged.is_none() {
                        let why = match other {
                            SourceId::Scientific => "scientific_notation",
                            SourceId::Empty => "empty",
                            _ => "invalid",
                        };
                        rep.add(
                            Entity::Member,
                            Code::CustomerIdUnusable,
                            Some(why),
                            Some(name),
                            Some(line),
                            Some(&email),
                            cid_raw.clone(),
                        );
                    }
                }
            }
            {
                let m = &mut self.members[midx as usize];
                if damaged.is_none() {
                    m.clean_rows += 1;
                }
                if name_unreadable && m.first.is_none() && m.last.is_none() {
                    m.name_unreadable = true;
                }
                let mut differ = false;
                for (slot, v) in [
                    (&mut m.first, &first),
                    (&mut m.last, &last),
                    (&mut m.full, &full),
                ] {
                    if v.is_empty() {
                        continue;
                    }
                    match slot {
                        None => *slot = Some(v.clone()),
                        Some(prev) if prev == v => {}
                        Some(_) => differ = true,
                    }
                }
                if !first.is_empty() || !last.is_empty() || !full.is_empty() {
                    m.name_unreadable = false;
                }
                match parse_bool(&opt_raw) {
                    Some(true) => m.any_true = true,
                    Some(false) => m.any_false = true,
                    None => {}
                }
                match created {
                    Resolved::Exact(t) => m.created = Some(m.created.map_or(t, |c| c.min(t))),
                    Resolved::Problem(DateProblem::Empty, _) => {}
                    Resolved::Problem(_, hint) => {
                        m.created_degraded = true;
                        degraded_created += 1;
                        if m.created_on.is_none() {
                            m.created_on = hint;
                        }
                    }
                }
                if differ && !m.field_conflict_reported {
                    m.field_conflict_reported = true;
                    rep.add(
                        Entity::Member,
                        Code::MemberFieldConflict,
                        None,
                        Some(name),
                        Some(line),
                        Some(&email),
                        "name",
                    );
                }
            }
            // --- entitlement ---
            let freq = parse_freq(&freq_raw);
            let status = if status_raw.is_empty() {
                None
            } else {
                parse_status(&status_raw)
            };
            let tokens: Vec<&str> = action
                .split(|c: char| !c.is_alphanumeric())
                .filter(|t| !t.is_empty())
                .collect();
            let has = |needle: &[&str]| {
                tokens
                    .iter()
                    .any(|t| needle.iter().any(|n| t.starts_with(n)))
            };
            let is_gift = tokens.iter().any(|t| {
                matches!(
                    *t,
                    "gift" | "gifted" | "comp" | "comped" | "complimentary" | "free"
                )
            }) && !action.contains("free_trial")
                && !action.contains("free trial");
            let mut flags: Vec<&'static str> = Vec::new();
            let mut st = status.unwrap_or(Status::Unknown);
            let kind = match freq {
                Freq::Month | Freq::Year => Some(Kind::Subscription),
                Freq::Custom => {
                    // Access granted outside billing. Without a status it is
                    // not known whether it is still granted.
                    if status.is_some()
                        && !matches!(st, Status::Expired | Status::Refunded | Status::Canceled)
                    {
                        st = Status::Comped;
                    }
                    Some(Kind::Subscription)
                }
                Freq::Unknown => {
                    flags.push("frequency_unknown");
                    rep.add(
                        Entity::Subscription,
                        Code::FrequencyUnknown,
                        None,
                        Some(name),
                        Some(line),
                        Some(&email),
                        freq_raw.clone(),
                    );
                    Some(Kind::Subscription)
                }
                Freq::None => {
                    if has(&["rent"]) {
                        Some(Kind::Rental)
                    } else if has(&["purchas", "buy", "bought", "tvod"]) {
                        Some(Kind::Purchase)
                    } else if has(&["follow"]) {
                        None
                    } else if is_gift || st == Status::Comped {
                        st = Status::Comped;
                        Some(Kind::Subscription)
                    } else if has(&["subscri", "svod"]) {
                        flags.push("frequency_unknown");
                        rep.add(
                            Entity::Subscription,
                            Code::FrequencyUnknown,
                            None,
                            Some(name),
                            Some(line),
                            Some(&email),
                            "",
                        );
                        Some(Kind::Subscription)
                    } else if status_raw.is_empty()
                        && pid_raw.is_empty()
                        && pname.is_empty()
                        && exp_raw.is_empty()
                    {
                        None
                    } else {
                        flags.push("entitlement_kind_unknown");
                        rep.add(
                            Entity::Subscription,
                            Code::KindUnknown,
                            None,
                            Some(name),
                            Some(line),
                            Some(&email),
                            "",
                        );
                        st = Status::Unknown;
                        Some(Kind::Subscription)
                    }
                }
            };
            if is_gift
                && kind == Some(Kind::Subscription)
                && matches!(st, Status::Active | Status::Trialing | Status::Unknown)
                && status.is_some()
            {
                st = Status::Comped;
            }
            // A damaged row that seems to hold nothing may have lost the
            // columns that said what it holds.
            let kind = if kind.is_none() && damaged.is_some() {
                st = Status::Unknown;
                flags.push("entitlement_kind_unknown");
                Some(Kind::Subscription)
            } else {
                kind
            };
            let Some(kind) = kind else {
                self.t_ent.rows_without_entitlement += 1;
                continue;
            };
            if kind == Kind::Subscription
                && !cols.has(Col::Frequency as usize)
                && !flags.contains(&"frequency_unknown")
                && !flags.contains(&"entitlement_kind_unknown")
            {
                flags.push("frequency_unknown");
                rep.add(
                    Entity::Subscription,
                    Code::FrequencyUnknown,
                    None,
                    Some(name),
                    Some(line),
                    Some(&email),
                    "the file has no frequency column",
                );
            }
            if status.is_none()
                && st == Status::Unknown
                && !flags.contains(&"entitlement_kind_unknown")
            {
                flags.push("status_unknown");
                rep.add(
                    Entity::Subscription,
                    Code::StatusUnknown,
                    None,
                    Some(name),
                    Some(line),
                    Some(&email),
                    status_raw.clone(),
                );
            }
            if let Some(code) = damaged {
                flags.push(match code {
                    Code::RowTruncated => "row_possibly_truncated",
                    Code::RowTooFewFields => "row_too_few_fields",
                    Code::RowStrayQuote => "row_stray_quote",
                    Code::RowMisaligned => "row_possibly_misaligned",
                    Code::RowAmbiguous => "row_ambiguous_fields",
                    _ => "row_duplicate_columns_disagree",
                });
                rep.add(
                    Entity::Subscription,
                    Code::SubDamagedRow,
                    None,
                    Some(name),
                    Some(line),
                    Some(&email),
                    code.slug(),
                );
            }
            // Product.
            let mut product: Option<String> = None;
            match canon_id(&pid_raw) {
                SourceId::Ok(id) => product = Some(id),
                other => {
                    if let Some(id) = catalog.product_by_name(&pname) {
                        product = Some(id.to_string());
                        if cols.has(Col::ProductId as usize) {
                            rep.add(
                                Entity::Subscription,
                                Code::ProductIdUnusable,
                                None,
                                Some(name),
                                Some(line),
                                Some(&email),
                                format!("{pid_raw} -> {pname}"),
                            );
                        }
                    } else {
                        let _ = other;
                        flags.push("product_unknown");
                        rep.add(
                            Entity::Subscription,
                            Code::ProductUnknown,
                            None,
                            Some(name),
                            Some(line),
                            Some(&email),
                            format!("{pid_raw} {pname}"),
                        );
                    }
                }
            }
            // Date.
            let date = if damaged.is_some() {
                if exp_raw.is_empty() {
                    DateState::Missing
                } else {
                    DateState::Problem(DateProblem::Unparseable, None, [None, None])
                }
            } else if exp_raw.is_empty() {
                DateState::Missing
            } else {
                if let Ok(p) = parse_ts(&exp_raw)
                    && p.zone == dates::Zone::Naive
                    && p.precision == dates::Precision::Second
                {
                    naive_dates += 1;
                }
                match dates::resolve_in(&exp_raw, &ev, self.opts.customers_naive_tz) {
                    Resolved::Exact(t) => DateState::Exact(t),
                    Resolved::Problem(p, hint) => {
                        DateState::Problem(p, hint, dates::calendar_candidates(&exp_raw))
                    }
                }
            };
            let platform = if platform_raw.is_empty() {
                None
            } else {
                Some(platform_raw)
            };
            let provider = if provider_raw.is_empty() {
                None
            } else if valid_provider_id(&provider_raw) {
                Some(provider_raw)
            } else {
                rep.add(
                    Entity::Subscription,
                    Code::ProviderIdInvalid,
                    None,
                    Some(name),
                    Some(line),
                    Some(&email),
                    provider_raw,
                );
                None
            };
            let coupon = [promo, coupon].into_iter().find(|c| !c.is_empty());
            let core = SubCore {
                kind,
                status: st,
                freq,
                date,
                platform,
                provider,
                coupon,
            };
            let key_product = product
                .clone()
                .map(|p| format!("id:{p}"))
                .unwrap_or_else(|| {
                    format!("?:{}:{}", pid_raw.to_lowercase(), pname.to_lowercase())
                });
            let key = (midx, format!("{key_product}|{}", kind as u8));
            if let Some(&si) = self.by_sub.get(&key) {
                self.t_ent.rows_merged += 1;
                let s = &mut self.subs[si as usize];
                if damaged.is_some() || s.damaged {
                    // One of the rows for this member and product cannot be
                    // read. It may say something different, so the readable
                    // row is kept but not trusted on its own.
                    if s.damaged && damaged.is_none() {
                        s.core = core;
                        s.flags = flags;
                        s.damaged = false;
                        s.line = line;
                        s.file = file_no;
                    }
                    if !s.conflict {
                        s.conflict = true;
                        rep.add(
                            Entity::Subscription,
                            Code::ConflictingRows,
                            Some("other_row_unreadable"),
                            Some(name),
                            Some(line),
                            Some(&email),
                            "another row for the same member and product is damaged",
                        );
                    }
                } else if s.core == core && s.flags == flags {
                    rep.add(
                        Entity::Row,
                        Code::DuplicateRow,
                        None,
                        Some(name),
                        Some(line),
                        Some(&email),
                        "",
                    );
                } else {
                    s.conflict = true;
                    rep.add(
                        Entity::Subscription,
                        Code::ConflictingRows,
                        None,
                        Some(name),
                        Some(line),
                        Some(&email),
                        format!("first seen at line {}", s.line),
                    );
                }
                continue;
            }
            let si = self.subs.len() as u32;
            self.by_sub.insert(key, si);
            self.subs.push(SubAcc {
                member: midx,
                product,
                product_label: if pname.is_empty() { None } else { Some(pname) },
                core,
                flags,
                conflict: false,
                damaged: damaged.is_some(),
                date_required: !cols.has(Col::ExpirationDate as usize),
                file: file_no,
                line,
            });
        }
        if trailing > 0 {
            rep.add(
                Entity::File,
                Code::TrailingDelimiters,
                None,
                Some(name),
                None,
                None,
                format!("{trailing} rows"),
            );
        }
        if repeated_headers > 0 {
            rep.add(
                Entity::File,
                Code::HeaderRepeated,
                None,
                Some(name),
                None,
                None,
                format!("{repeated_headers} rows"),
            );
        }
        if naive_dates > 0 {
            let (code, detail) = match self.opts.customers_naive_tz {
                Some(tz) => (
                    Code::NaiveZoneApplied,
                    format!("{naive_dates} values read as {tz}"),
                ),
                None => (
                    Code::NaiveZoneMissing,
                    format!("{naive_dates} values; give --customers-naive-tz"),
                ),
            };
            rep.add(Entity::File, code, None, Some(name), None, None, detail);
        }
        if degraded_created > 0 {
            rep.add(
                Entity::File,
                Code::CreatedDateDegraded,
                None,
                Some(name),
                None,
                None,
                format!("{degraded_created} rows"),
            );
        }
        finish(&rows, fr, rep);
        Ok(())
    }

    /// Finish: build members, subscriptions and purchases into the plan.
    pub fn finish(
        mut self,
        catalog: &mut Catalog,
        plan: &mut ImportPlan,
        rep: &mut MoveReport,
    ) -> (Tally, EntitlementTally) {
        let tenant = self.tenant.clone();
        // The lookup tables are no longer needed; free them before the plan
        // is built.
        self.by_email = HashMap::new();
        self.by_id = HashMap::new();
        self.by_sub = HashMap::new();
        // Member ids.
        let mut member_ids: Vec<String> = Vec::with_capacity(self.members.len());
        let mut member_status: Vec<u8> = vec![0; self.members.len()];
        for m in &mut self.members {
            m.ids.sort_by_key(|a| (a.len(), a.clone()));
            let by_id = !m.id_conflict && !m.ids.is_empty();
            member_ids.push(if by_id {
                stable_id("mem", &tenant, "member", &m.ids[0])
            } else {
                stable_id("mem", &tenant, "member-email", &m.email)
            });
        }
        // Subscriptions.
        let subs = std::mem::take(&mut self.subs);
        for s in subs {
            let m = &self.members[s.member as usize];
            let file = self.files[s.file as usize].clone();
            let file = Some(file.as_str());
            let email = m.email.clone();
            let mid = member_ids[s.member as usize].clone();
            let mut flags: Vec<String> = s.flags.iter().map(|f| f.to_string()).collect();
            let c = &s.core;
            // Transactions second opinion.
            let mut tx_exact: Option<i64> = None;
            let mut tx_unusable = false;
            let mut tx_found = false;
            if let Some(pid) = &s.product {
                let mut keys: Vec<String> = if m.id_conflict {
                    Vec::new()
                } else {
                    m.ids.iter().map(|i| format!("i:{i}|{pid}")).collect()
                };
                keys.push(format!("e:{email}|{pid}"));
                for k in keys {
                    if let Some(a) = self.tx.get(&k) {
                        // Charges found by customer id must be this
                        // member's: if they name an email, it is theirs.
                        if a.emails_differ || a.email.as_ref().is_some_and(|e| *e != email) {
                            continue;
                        }
                        tx_found = true;
                        tx_unusable |= a.unusable;
                        if let Some(t) = a.max_exact {
                            match tx_exact {
                                Some(prev) if prev != t => tx_unusable = true,
                                _ => tx_exact = Some(t),
                            }
                        }
                    }
                }
            }
            let tx_good = if tx_found && !tx_unusable {
                tx_exact
            } else {
                None
            };
            let mut date: Option<i64> = None;
            let mut hint: Option<String> = None;
            let entity = if c.kind == Kind::Subscription {
                Entity::Subscription
            } else {
                Entity::Purchase
            };
            let date_matters = match c.kind {
                Kind::Subscription => true,
                Kind::Rental => true,
                Kind::Purchase => false,
            };
            if s.conflict {
                flags.push("conflicting_rows".into());
            } else if date_matters {
                match c.date {
                    DateState::Exact(t) => match tx_good {
                        Some(x) if x != t && c.kind == Kind::Subscription => {
                            flags.push("date_conflicts_with_transactions".into());
                            rep.add(
                                entity,
                                Code::DateConflictTransactions,
                                None,
                                file,
                                Some(s.line),
                                Some(&email),
                                format!("{} vs {}", fmt_utc(t), fmt_utc(x)),
                            );
                        }
                        _ => date = Some(t),
                    },
                    DateState::Problem(p, h, cands) => {
                        // The transactions date must not contradict what can
                        // still be read of the customers date (same calendar
                        // day, give or take one for the unknown zone).
                        let contradicts = |x: i64| {
                            let day =
                                chrono::DateTime::from_timestamp(x, 0).map(|d| d.date_naive());
                            let known: Vec<NaiveDate> = cands.iter().flatten().copied().collect();
                            match day {
                                Some(day) => {
                                    !known.is_empty()
                                        && !known.iter().any(|k| (day - *k).num_days().abs() <= 1)
                                }
                                None => true,
                            }
                        };
                        if let (Some(x), true) =
                            (tx_good, c.kind == Kind::Subscription && s.flags.is_empty())
                            && contradicts(x)
                        {
                            flags.push("date_conflicts_with_transactions".into());
                            rep.add(
                                entity,
                                Code::DateConflictTransactions,
                                Some(p.name()),
                                file,
                                Some(s.line),
                                Some(&email),
                                fmt_utc(x),
                            );
                        } else if let (Some(x), true) =
                            (tx_good, c.kind == Kind::Subscription && s.flags.is_empty())
                        {
                            date = Some(x);
                            rep.add(
                                entity,
                                Code::DateFromTransactions,
                                Some(p.name()),
                                file,
                                Some(s.line),
                                Some(&email),
                                fmt_utc(x),
                            );
                        } else {
                            hint = h.map(|d| d.to_string());
                            flags.push(format!("date_{}", p.name()));
                            rep.add(
                                entity,
                                Code::DateUnusable,
                                Some(p.name()),
                                file,
                                Some(s.line),
                                Some(&email),
                                hint.clone().unwrap_or_default(),
                            );
                        }
                    }
                    DateState::Missing => {
                        let needed = s.date_required
                            || match c.kind {
                                Kind::Rental => true,
                                _ => matches!(
                                    c.status,
                                    Status::Active
                                        | Status::Trialing
                                        | Status::Canceled
                                        | Status::PastDue
                                ),
                            };
                        if let (Some(x), true) = (
                            tx_good,
                            needed && c.kind == Kind::Subscription && s.flags.is_empty(),
                        ) {
                            date = Some(x);
                            rep.add(
                                entity,
                                Code::DateFromTransactions,
                                Some("empty"),
                                file,
                                Some(s.line),
                                Some(&email),
                                fmt_utc(x),
                            );
                        } else if needed {
                            flags.push("date_missing".into());
                            rep.add(
                                entity,
                                Code::DateMissing,
                                None,
                                file,
                                Some(s.line),
                                Some(&email),
                                "",
                            );
                        }
                    }
                }
            }
            // Product and plan.
            let product_id = s
                .product
                .as_deref()
                .map(|p| catalog.ensure_product(p, s.product_label.as_deref(), rep));
            let source_platform = c.platform.clone();
            let billing = c.platform.as_deref().and_then(billing_platform);
            match c.kind {
                Kind::Subscription => {
                    let interval = match c.freq {
                        Freq::Month => Some("month"),
                        Freq::Year => Some("year"),
                        Freq::Custom => Some("none"),
                        _ if c.status == Status::Comped => Some("none"),
                        _ => None,
                    };
                    let plan_id = match (&s.product, interval) {
                        (Some(p), Some(i @ ("month" | "year"))) => Some(catalog.ensure_plan(p, i)),
                        _ => None,
                    };
                    if billing.is_none() {
                        rep.add(
                            Entity::Subscription,
                            Code::PlatformUnknown,
                            None,
                            file,
                            Some(s.line),
                            Some(&email),
                            source_platform.clone().unwrap_or_default(),
                        );
                    }
                    let renews = matches!(
                        c.status,
                        Status::Active | Status::Trialing | Status::PastDue
                    );
                    let next_renewal = if renews && flags.is_empty() {
                        date
                    } else {
                        None
                    };
                    let access_until = if flags.iter().any(|f| {
                        f.starts_with("date_") || f.starts_with("row_") || f == "conflicting_rows"
                    }) {
                        None
                    } else {
                        date
                    };
                    if let (Some(t), Some(as_of)) = (next_renewal, self.opts.as_of)
                        && t < as_of
                    {
                        rep.add(
                            Entity::Subscription,
                            Code::RenewalInPast,
                            None,
                            file,
                            Some(s.line),
                            Some(&email),
                            fmt_utc(t),
                        );
                    }
                    let movable = billing == Some("stripe") && c.provider.is_some();
                    if !movable && renews {
                        self.t_ent.billing_not_movable += 1;
                    }
                    let rank = match c.status {
                        Status::Active
                        | Status::Trialing
                        | Status::Comped
                        | Status::Paused
                        | Status::PastDue => 5,
                        Status::Unknown => 4,
                        Status::Canceled => 3,
                        Status::Expired | Status::Refunded => 2,
                    };
                    let ms = &mut member_status[s.member as usize];
                    *ms = (*ms).max(rank);
                    self.t_ent.subscriptions_planned += 1;
                    if !flags.is_empty() {
                        self.t_ent.subscriptions_needing_human += 1;
                    }
                    if next_renewal.is_some() {
                        self.t_ent.renewals_exact += 1;
                    }
                    let key = format!(
                        "{}|{}",
                        mid,
                        s.product.clone().unwrap_or_else(|| format!(
                            "?{}",
                            s.product_label.clone().unwrap_or_default()
                        ))
                    );
                    plan.subscriptions.push(PlanSubscription {
                        id: stable_id("sub", &tenant, "subscription", &key),
                        member_id: mid,
                        member_email: email,
                        plan_id,
                        product_id,
                        source_product_id: s.product.clone(),
                        status: c.status.name().into(),
                        interval: interval.map(str::to_string),
                        next_renewal_at: next_renewal.map(fmt_utc),
                        access_until: access_until.map(fmt_utc),
                        date_hint: hint,
                        billing_platform: billing.unwrap_or("unknown").into(),
                        source_platform,
                        billing_movable: movable,
                        provider_customer_id: c.provider.clone(),
                        coupon: c.coupon.clone(),
                        needs_human: flags,
                    });
                }
                Kind::Purchase | Kind::Rental => {
                    let rental = c.kind == Kind::Rental;
                    if matches!(c.status, Status::Refunded | Status::Expired) && !rental {
                        self.t_ent.not_moved += 1;
                        rep.add(
                            Entity::Purchase,
                            Code::RentalExpired,
                            Some("revoked"),
                            file,
                            Some(s.line),
                            Some(&email),
                            c.status.name(),
                        );
                        continue;
                    }
                    if rental
                        && let (Some(t), Some(as_of)) = (date, self.opts.as_of)
                        && t <= as_of
                    {
                        self.t_ent.not_moved += 1;
                        rep.add(
                            Entity::Purchase,
                            Code::RentalExpired,
                            None,
                            file,
                            Some(s.line),
                            Some(&email),
                            fmt_utc(t),
                        );
                        continue;
                    }
                    let ms = &mut member_status[s.member as usize];
                    *ms = (*ms).max(1);
                    self.t_ent.purchases_planned += 1;
                    let key = format!(
                        "{}|{}|{}",
                        mid,
                        s.product.clone().unwrap_or_else(|| format!(
                            "?{}",
                            s.product_label.clone().unwrap_or_default()
                        )),
                        if rental { "rental" } else { "purchase" }
                    );
                    plan.purchases.push(PlanPurchase {
                        id: stable_id("pur", &tenant, "purchase", &key),
                        member_id: mid,
                        member_email: email,
                        product_id,
                        source_product_id: s.product.clone(),
                        kind: if rental { "rental" } else { "purchase" }.into(),
                        expires_at: if rental && flags.is_empty() {
                            date.map(fmt_utc)
                        } else {
                            None
                        },
                        date_hint: hint,
                        coupon: c.coupon.clone(),
                        needs_human: flags,
                    });
                }
            }
        }
        // Members.
        for (i, m) in self.members.iter().enumerate() {
            let mut needs: Vec<String> = Vec::new();
            let file = self.files[m.file as usize].as_str();
            for (cond, why, code) in [
                (
                    m.clean_rows == 0,
                    "only_seen_in_damaged_rows",
                    Code::MemberOnlyDamagedRows,
                ),
                (
                    m.id_conflict,
                    "customer_id_conflict",
                    Code::CustomerIdConflict,
                ),
                (
                    m.name_unreadable,
                    "name_unreadable",
                    Code::MemberNameUnreadable,
                ),
            ] {
                if cond {
                    needs.push(why.into());
                    rep.add(
                        Entity::Member,
                        code,
                        None,
                        Some(file),
                        Some(m.line),
                        Some(&m.email),
                        "",
                    );
                }
            }
            if !m.any_true && !m.any_false {
                rep.add(
                    Entity::Member,
                    Code::OptInUnknown,
                    None,
                    Some(file),
                    Some(m.line),
                    Some(&m.email),
                    "",
                );
            } else if m.any_true && m.any_false {
                rep.add(
                    Entity::Member,
                    Code::MemberFieldConflict,
                    None,
                    Some(file),
                    Some(m.line),
                    Some(&m.email),
                    "marketing_opt_in",
                );
            }
            let status = match member_status[i] {
                5 => "subscribed",
                4 => "unknown",
                3 => "canceled",
                2 => "lapsed",
                1 => "buyer",
                _ => "registered",
            };
            plan.members.push(PlanMember {
                id: member_ids[i].clone(),
                id_basis: if !m.id_conflict && !m.ids.is_empty() {
                    "customer_id"
                } else {
                    "email"
                }
                .into(),
                source_customer_ids: m.ids.clone(),
                email: m.email.clone(),
                first_name: m.first.clone(),
                last_name: m.last.clone(),
                full_name: m.full.clone().or_else(|| {
                    let parts: Vec<&str> = [m.first.as_deref(), m.last.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect();
                    if parts.is_empty() {
                        None
                    } else {
                        Some(parts.join(" "))
                    }
                }),
                created_at: m.created.map(fmt_utc),
                created_on: if m.created.is_none() {
                    m.created_on.map(|d| d.to_string())
                } else {
                    None
                },
                marketing_opt_in: m.any_true && !m.any_false,
                status: status.into(),
                needs_human: needs,
            });
        }
        plan.members.sort_by(|a, b| a.email.cmp(&b.email));
        plan.subscriptions.sort_by(|a, b| a.id.cmp(&b.id));
        plan.purchases.sort_by(|a, b| a.id.cmp(&b.id));
        self.t_members.planned = plan.members.len() as u64;
        self.t_members.planned_needing_human = plan
            .members
            .iter()
            .filter(|m| !m.needs_human.is_empty())
            .count() as u64;
        self.t_members.check();
        let e = &mut self.t_ent;
        e.balanced = e.input_rows
            == e.subscriptions_planned
                + e.purchases_planned
                + e.rows_merged
                + e.rows_without_entitlement
                + e.not_moved;
        (self.t_members, self.t_ent)
    }
}
