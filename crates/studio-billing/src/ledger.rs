//! Per-tenant double-entry ledger in integer minor units.
//!
//! Every money movement is one [`Transaction`] made of postings whose debits
//! equal its credits; a transaction that does not balance is refused, so the
//! books can never be out by a cent. Balances are kept signed, debit-positive:
//! assets and expenses are normally positive, income and liabilities negative,
//! and the sum over all accounts is always exactly zero.

use crate::ids::{ChargeId, InvoiceId, MemberId};
use crate::store::Table;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The tenant's chart of accounts.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Account {
    /// Asset: the tenant's balance held at the payment processor.
    Clearing,
    /// Asset: money paid out to the tenant's bank.
    PaidOut,
    /// Asset: money withdrawn by the processor while a dispute is open.
    DisputeHold,
    /// Liability: credit owed to members (negative invoice totals), applied to
    /// their later invoices. In debit when members owe more than they are
    /// owed: invoices too small to charge are carried to the next one.
    CustomerCredit,
    /// Income: subscription invoices, recognised when paid.
    SubscriptionRevenue,
    /// Income: rentals.
    RentalRevenue,
    /// Income: one-off purchases.
    PurchaseRevenue,
    /// Contra-income: refunds to members.
    Refunds,
    /// Expense: payment-processor fees.
    ProcessorFees,
    /// Expense: the platform's fixed monthly fee and percent-of-volume fee.
    PlatformFees,
    /// Expense: fees charged by the processor for disputes.
    DisputeFees,
    /// Expense: disputes lost.
    DisputeLosses,
}

impl Account {
    pub const ALL: [Account; 12] = [
        Account::Clearing,
        Account::PaidOut,
        Account::DisputeHold,
        Account::CustomerCredit,
        Account::SubscriptionRevenue,
        Account::RentalRevenue,
        Account::PurchaseRevenue,
        Account::Refunds,
        Account::ProcessorFees,
        Account::PlatformFees,
        Account::DisputeFees,
        Account::DisputeLosses,
    ];
}

/// What a transaction records.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxKind {
    InvoicePayment,
    InvoiceCredit,
    Sale,
    Refund,
    DisputeOpened,
    DisputeWon,
    DisputeLost,
    PlatformMonthlyFee,
    Payout,
}

/// One side of a transaction. Exactly one of `debit` / `credit` is non-zero.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Posting {
    pub account: Account,
    pub debit: i64,
    pub credit: i64,
}

/// A balanced set of postings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transaction {
    pub seq: u64,
    pub at: Timestamp,
    pub kind: TxKind,
    pub postings: Vec<Posting>,
    pub member: Option<MemberId>,
    pub invoice: Option<InvoiceId>,
    pub charge: Option<ChargeId>,
}

/// Why a transaction was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LedgerError {
    Unbalanced { debits: i64, credits: i64 },
    NonPositivePosting,
    Empty,
}

/// Builder for one transaction.
#[derive(Clone, Debug)]
pub struct Entry {
    at: Timestamp,
    kind: TxKind,
    postings: Vec<Posting>,
    member: Option<MemberId>,
    invoice: Option<InvoiceId>,
    charge: Option<ChargeId>,
}

impl Entry {
    pub fn new(at: Timestamp, kind: TxKind) -> Self {
        Entry {
            at,
            kind,
            postings: Vec::new(),
            member: None,
            invoice: None,
            charge: None,
        }
    }
    /// Add a debit; zero amounts are skipped.
    pub fn debit(mut self, account: Account, amount: i64) -> Self {
        if amount != 0 {
            self.postings.push(Posting {
                account,
                debit: amount,
                credit: 0,
            });
        }
        self
    }
    /// Add a credit; zero amounts are skipped.
    pub fn credit(mut self, account: Account, amount: i64) -> Self {
        if amount != 0 {
            self.postings.push(Posting {
                account,
                debit: 0,
                credit: amount,
            });
        }
        self
    }
    pub fn member(mut self, m: MemberId) -> Self {
        self.member = Some(m);
        self
    }
    pub fn invoice(mut self, i: InvoiceId) -> Self {
        self.invoice = Some(i);
        self
    }
    pub fn charge(mut self, c: ChargeId) -> Self {
        self.charge = Some(c);
        self
    }
}

/// One tenant's books.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    pub(crate) transactions: Table<Transaction>,
    pub(crate) balances: BTreeMap<Account, i64>,
}

impl Ledger {
    /// Post an entry. An entry with no non-zero postings is a no-op (`Ok(None)`).
    pub fn post(&mut self, entry: Entry) -> Result<Option<u64>, LedgerError> {
        if entry.postings.is_empty() {
            return Ok(None);
        }
        let mut debits: i64 = 0;
        let mut credits: i64 = 0;
        for p in &entry.postings {
            if p.debit < 0 || p.credit < 0 || (p.debit == 0) == (p.credit == 0) {
                return Err(LedgerError::NonPositivePosting);
            }
            debits += p.debit;
            credits += p.credit;
        }
        if debits != credits {
            return Err(LedgerError::Unbalanced { debits, credits });
        }
        for p in &entry.postings {
            *self.balances.entry(p.account).or_insert(0) += p.debit - p.credit;
        }
        let seq = self.transactions.len() as u64;
        self.transactions.push(Transaction {
            seq,
            at: entry.at,
            kind: entry.kind,
            postings: entry.postings,
            member: entry.member,
            invoice: entry.invoice,
            charge: entry.charge,
        });
        Ok(Some(seq))
    }

    /// Signed balance of one account: debits minus credits.
    pub fn balance(&self, account: Account) -> i64 {
        self.balances.get(&account).copied().unwrap_or(0)
    }

    /// Signed balance of every account (zero balances included).
    pub fn trial_balance(&self) -> BTreeMap<Account, i64> {
        Account::ALL
            .iter()
            .map(|a| (*a, self.balance(*a)))
            .collect()
    }

    pub fn transactions(&self) -> &Table<Transaction> {
        &self.transactions
    }

    /// Recompute every balance from the transactions and check that each
    /// transaction balances, the running balances match, and the whole ledger
    /// sums to zero. Returns a description of the first problem found.
    pub fn verify(&self) -> Result<(), String> {
        let mut recomputed: BTreeMap<Account, i64> = BTreeMap::new();
        for t in &self.transactions {
            let d: i64 = t.postings.iter().map(|p| p.debit).sum();
            let c: i64 = t.postings.iter().map(|p| p.credit).sum();
            if d != c {
                return Err(format!("transaction {} unbalanced: {d} != {c}", t.seq));
            }
            for p in &t.postings {
                *recomputed.entry(p.account).or_insert(0) += p.debit - p.credit;
            }
        }
        for a in Account::ALL {
            let want = recomputed.get(&a).copied().unwrap_or(0);
            if want != self.balance(a) {
                return Err(format!(
                    "balance of {a:?} is {} but postings sum to {want}",
                    self.balance(a)
                ));
            }
        }
        let total: i64 = recomputed.values().sum();
        if total != 0 {
            return Err(format!("ledger does not sum to zero: {total}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_unbalanced() {
        let mut l = Ledger::default();
        let e = Entry::new(Timestamp(0), TxKind::Sale)
            .debit(Account::Clearing, 100)
            .credit(Account::RentalRevenue, 99);
        assert_eq!(
            l.post(e),
            Err(LedgerError::Unbalanced {
                debits: 100,
                credits: 99
            })
        );
        assert!(l.transactions().is_empty());
        let e = Entry::new(Timestamp(0), TxKind::Sale)
            .debit(Account::Clearing, 100)
            .credit(Account::RentalRevenue, 100);
        assert_eq!(l.post(e), Ok(Some(0)));
        assert_eq!(l.balance(Account::Clearing), 100);
        assert_eq!(l.balance(Account::RentalRevenue), -100);
        l.verify().unwrap();
    }
}
