//! Storing the engine's state in pieces.
//!
//! The engine keeps its state in dense tables. A server with 10,000 members
//! cannot rewrite all of it for every command, so the state can also be held
//! as a *working set*: the head (clock, counters, balances), the catalogue,
//! and only the members a command touches. The engine code is the same either
//! way; a [`Table`] knows how many rows exist and holds the ones it was given.
//!
//! ```text
//! let before = BillingState::from_parts(parts)?;     // what the store holds
//! let mut engine = Engine::from_state(before.clone());
//! engine.subscribe(...);
//! let changes = engine.state().changes_since(&before)?;  // write these, atomically
//! ```
//!
//! The changes are found by comparing the two states, not by the engine
//! remembering to mark what it touched, so a change cannot be missed.
//!
//! What a working set must contain, for the command about to run:
//! * [`Parts::head`] and every plan and coupon, always;
//! * for each member involved, every record and index entry carrying that
//!   member's id, and that member's jobs;
//! * the product being bought; the idempotency entry under the command's key;
//!   for a webhook, the entries for its event, charge, refund and dispute ids.
//!
//! Jobs that are not in the working set are not run, so a command for one
//! member only runs that member's own overdue renewals; members do not depend
//! on each other, and each job is processed at the instant it was due whenever
//! it is loaded. Only states with exactly one tenant can be split.

use crate::ids::MemberId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::{Index, IndexMut};

/// An append-only, densely numbered table that may hold only some of its rows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table<T> {
    /// Rows that exist, whether or not they are held here.
    len: u64,
    rows: BTreeMap<u64, T>,
}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Table {
            len: 0,
            rows: BTreeMap::new(),
        }
    }
}

impl<T> Table<T> {
    /// How many rows exist (not how many are held).
    pub fn len(&self) -> usize {
        self.len as usize
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn push(&mut self, row: T) {
        self.rows.insert(self.len, row);
        self.len += 1;
    }
    /// A row, if it exists and is held.
    pub fn get(&self, i: usize) -> Option<&T> {
        self.rows.get(&(i as u64))
    }
    /// The held rows, in id order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> + ExactSizeIterator {
        self.rows.values()
    }
    pub fn first(&self) -> Option<&T> {
        self.rows.values().next()
    }
    pub fn last(&self) -> Option<&T> {
        self.rows.values().next_back()
    }
}

impl<T> Index<usize> for Table<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        self.rows
            .get(&(i as u64))
            .unwrap_or_else(|| panic!("row {i} is not in the working set"))
    }
}

impl<T> IndexMut<usize> for Table<T> {
    fn index_mut(&mut self, i: usize) -> &mut T {
        self.rows
            .get_mut(&(i as u64))
            .unwrap_or_else(|| panic!("row {i} is not in the working set"))
    }
}

impl<'a, T> IntoIterator for &'a Table<T> {
    type Item = &'a T;
    type IntoIter = std::collections::btree_map::Values<'a, u64, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.rows.values()
    }
}

/// Which numbered table a [`Record`] belongs to.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecordKind {
    Plan,
    Product,
    Coupon,
    Member,
    Subscription,
    Invoice,
    Charge,
    Purchase,
    LedgerEntry,
}

impl RecordKind {
    pub const ALL: [RecordKind; 9] = [
        RecordKind::Plan,
        RecordKind::Product,
        RecordKind::Coupon,
        RecordKind::Member,
        RecordKind::Subscription,
        RecordKind::Invoice,
        RecordKind::Charge,
        RecordKind::Purchase,
        RecordKind::LedgerEntry,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            RecordKind::Plan => "plan",
            RecordKind::Product => "product",
            RecordKind::Coupon => "coupon",
            RecordKind::Member => "member",
            RecordKind::Subscription => "subscription",
            RecordKind::Invoice => "invoice",
            RecordKind::Charge => "charge",
            RecordKind::Purchase => "purchase",
            RecordKind::LedgerEntry => "ledger",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// Which keyed collection an [`IndexEntry`] belongs to.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IndexKind {
    /// Idempotency key -> stored result.
    Key,
    /// Provider charge id -> charge.
    ChargeRef,
    /// Provider refund ids already booked.
    RefundRef,
    /// Provider dispute id -> dispute.
    Dispute,
    /// Webhook event ids already seen.
    Event,
}

impl IndexKind {
    pub const ALL: [IndexKind; 5] = [
        IndexKind::Key,
        IndexKind::ChargeRef,
        IndexKind::RefundRef,
        IndexKind::Dispute,
        IndexKind::Event,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            IndexKind::Key => "key",
            IndexKind::ChargeRef => "charge_ref",
            IndexKind::RefundRef => "refund_ref",
            IndexKind::Dispute => "dispute",
            IndexKind::Event => "event",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// One numbered row as JSON. `member` is set on everything that belongs to a
/// member, so a store can fetch a member's records in one query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub kind: RecordKind,
    pub id: u64,
    pub member: Option<u64>,
    pub doc: String,
}

/// One keyed row as JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    pub kind: IndexKind,
    pub key: String,
    pub member: Option<u64>,
    pub doc: String,
}

/// One scheduled job. `job` is opaque and unique among jobs due at `due_at`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct JobRow {
    pub due_at: i64,
    pub job: String,
    pub member: Option<u64>,
}

/// A state, or part of one, as rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parts {
    pub head: String,
    pub records: Vec<Record>,
    pub index: Vec<IndexEntry>,
    pub jobs: Vec<JobRow>,
}

/// What a command changed. Records and index entries are only ever added or
/// replaced, never removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub head: String,
    pub records: Vec<Record>,
    pub index: Vec<IndexEntry>,
    pub jobs_added: Vec<JobRow>,
    pub jobs_removed: Vec<JobRow>,
}

/// Why a state could not be split or put together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "billing state: {}", self.0)
    }
}
impl std::error::Error for StoreError {}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        StoreError(e.to_string())
    }
}

/// Number of rows in each table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Lens {
    pub plans: u64,
    pub products: u64,
    pub coupons: u64,
    pub members: u64,
    pub subscriptions: u64,
    pub invoices: u64,
    pub charges: u64,
    pub purchases: u64,
    pub ledger: u64,
}

pub(crate) fn sparse<T>(len: u64) -> Table<T> {
    Table {
        len,
        rows: BTreeMap::new(),
    }
}

pub(crate) fn put<T: DeserializeOwned>(
    t: &mut Table<T>,
    id: u64,
    doc: &str,
) -> Result<(), StoreError> {
    if id >= t.len {
        return Err(StoreError(format!("row {id} is past the end of its table")));
    }
    t.rows.insert(id, serde_json::from_str(doc)?);
    Ok(())
}

/// Append the rows of `now` that `before` does not hold in the same form.
pub(crate) fn diff<T: Serialize + PartialEq>(
    out: &mut Vec<Record>,
    kind: RecordKind,
    now: &Table<T>,
    before: &Table<T>,
    member: impl Fn(&T) -> Option<MemberId>,
) -> Result<(), StoreError> {
    for (id, row) in &now.rows {
        if before.rows.get(id) != Some(row) {
            out.push(Record {
                kind,
                id: *id,
                member: member(row).map(|m| m.0),
                doc: serde_json::to_string(row)?,
            });
        }
    }
    Ok(())
}
