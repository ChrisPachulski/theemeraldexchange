//! A deterministic simulated payment provider: the stand-in for Stripe test
//! clocks. Cards decline in scheduled windows, expire, and succeed again on
//! retry; disputes are opened against charges and resolve later, surfacing as
//! webhook events when the simulated clock passes them.

use crate::money::{BPS, Rounding, mul_div};
use crate::provider::*;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// How a simulated card behaves over time.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimCard {
    /// Charges at or after this instant decline with `expired_card`.
    pub expires_at: Option<Timestamp>,
    /// Half-open windows `[from, to)` in which charges decline with
    /// `insufficient_funds`.
    pub decline_windows: Vec<(Timestamp, Timestamp)>,
}

impl SimCard {
    /// A card that always works.
    pub fn good() -> Self {
        SimCard::default()
    }
    /// A card that never works.
    pub fn always_declines() -> Self {
        SimCard {
            expires_at: Some(Timestamp(i64::MIN)),
            decline_windows: Vec::new(),
        }
    }
    /// Decline code for a charge at `at`, or `None` if it succeeds.
    pub fn decline_code(&self, at: Timestamp) -> Option<&'static str> {
        if self.expires_at.is_some_and(|e| at >= e) {
            return Some("expired_card");
        }
        if self
            .decline_windows
            .iter()
            .any(|(a, b)| *a <= at && at < *b)
        {
            return Some("insufficient_funds");
        }
        None
    }
}

/// Fee schedule of the simulated processor.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimConfig {
    /// Processing fee: `round_half_up(amount * fee_bps / 10000) + fee_fixed`.
    pub fee_bps: i64,
    pub fee_fixed: i64,
    /// Fee withdrawn when a dispute opens.
    pub dispute_fee: i64,
    /// Whether the dispute fee is returned when the dispute is won.
    pub return_dispute_fee_on_win: bool,
}

impl Default for SimConfig {
    fn default() -> Self {
        SimConfig {
            fee_bps: 290,
            fee_fixed: 30,
            dispute_fee: 1500,
            return_dispute_fee_on_win: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SimCharge {
    amount: i64,
    at: Timestamp,
    refunded: i64,
    disputed: bool,
}

/// Why the simulator refused to open a dispute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SimError {
    UnknownCharge,
    AlreadyDisputed,
    NothingToDispute,
}

/// The simulated provider. Fully serialisable, so a simulation can be
/// checkpointed together with the engine state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimProvider {
    pub config: SimConfig,
    clock: Timestamp,
    cards: BTreeMap<String, SimCard>,
    customers: Vec<Option<String>>,
    charges: Vec<SimCharge>,
    /// Key -> (customer, amount, answer).
    charge_keys: BTreeMap<String, (String, i64, ChargeOutcome)>,
    refund_keys: BTreeMap<String, String>,
    customer_keys: BTreeMap<String, usize>,
    payout_keys: BTreeMap<String, String>,
    refunds: u64,
    payouts: u64,
    disputes: u64,
    events: u64,
    scheduled: BTreeSet<(Timestamp, u64)>,
    scheduled_events: BTreeMap<u64, WebhookEvent>,
    outbox: Vec<WebhookEvent>,
    /// Count of charge attempts that reached the simulator (for assertions).
    pub charge_attempts: u64,
}

impl SimProvider {
    pub fn new(config: SimConfig) -> Self {
        SimProvider {
            config,
            clock: Timestamp(i64::MIN),
            cards: BTreeMap::new(),
            customers: Vec::new(),
            charges: Vec::new(),
            charge_keys: BTreeMap::new(),
            refund_keys: BTreeMap::new(),
            customer_keys: BTreeMap::new(),
            payout_keys: BTreeMap::new(),
            refunds: 0,
            payouts: 0,
            disputes: 0,
            events: 0,
            scheduled: BTreeSet::new(),
            scheduled_events: BTreeMap::new(),
            outbox: Vec::new(),
            charge_attempts: 0,
        }
    }

    /// Register a card under a token, as a test would create a payment method.
    pub fn register_card(&mut self, token: &str, card: SimCard) {
        self.cards.insert(token.to_string(), card);
    }

    /// Number and total amount of the charges that succeeded here: what the
    /// card networks actually moved, to reconcile against the engine.
    pub fn successful_charges(&self) -> (usize, i64) {
        (
            self.charges.len(),
            self.charges.iter().map(|c| c.amount).sum(),
        )
    }

    /// Number of payouts made here.
    pub fn payouts(&self) -> u64 {
        self.payouts
    }

    /// The simulated clock.
    pub fn clock(&self) -> Timestamp {
        self.clock
    }

    /// Advance the simulated clock; events scheduled at or before `to` become
    /// deliverable (see [`SimProvider::drain_events`]).
    pub fn advance(&mut self, to: Timestamp) {
        if to > self.clock {
            self.clock = to;
        }
        while let Some(&(at, n)) = self.scheduled.first() {
            if at > self.clock {
                break;
            }
            self.scheduled.remove(&(at, n));
            if let Some(ev) = self.scheduled_events.remove(&n) {
                self.outbox.push(ev);
            }
        }
    }

    /// Take the webhook events emitted so far, in emission order.
    pub fn drain_events(&mut self) -> Vec<WebhookEvent> {
        std::mem::take(&mut self.outbox)
    }

    fn schedule(&mut self, at: Timestamp, kind: WebhookKind) {
        let n = self.events;
        self.events += 1;
        self.scheduled.insert((at, n));
        self.scheduled_events.insert(
            n,
            WebhookEvent {
                id: format!("evt_sim_{n}"),
                kind,
            },
        );
    }

    fn charge_index(charge: &str) -> Option<usize> {
        charge.strip_prefix("ch_sim_")?.parse().ok()
    }

    /// A cardholder disputes a charge at `at` for everything not yet refunded.
    /// If `close` is given the dispute resolves at that instant (`true` = the
    /// merchant wins). Emits `DisputeOpened` / `DisputeClosed` webhooks when
    /// the clock reaches them. Returns the dispute id.
    pub fn open_dispute(
        &mut self,
        charge: &str,
        at: Timestamp,
        close: Option<(Timestamp, bool)>,
    ) -> Result<String, SimError> {
        let idx = Self::charge_index(charge).ok_or(SimError::UnknownCharge)?;
        let fee = self.config.dispute_fee;
        let give_back = self.config.return_dispute_fee_on_win;
        let ch = self.charges.get_mut(idx).ok_or(SimError::UnknownCharge)?;
        if ch.disputed {
            return Err(SimError::AlreadyDisputed);
        }
        let amount = ch.amount - ch.refunded;
        if amount <= 0 {
            return Err(SimError::NothingToDispute);
        }
        ch.disputed = true;
        let id = format!("dp_sim_{}", self.disputes);
        self.disputes += 1;
        self.schedule(
            at,
            WebhookKind::DisputeOpened {
                dispute: id.clone(),
                charge: charge.to_string(),
                amount,
                fee,
                at,
            },
        );
        if let Some((closed_at, won)) = close {
            self.schedule(
                closed_at,
                WebhookKind::DisputeClosed {
                    dispute: id.clone(),
                    won,
                    fee_returned: if won && give_back { fee } else { 0 },
                    at: closed_at,
                },
            );
        }
        Ok(id)
    }

    /// A refund issued outside the engine (for example from the processor's
    /// dashboard). Surfaces only as a `RefundCreated` webhook.
    pub fn external_refund(&mut self, charge: &str, amount: i64, at: Timestamp) -> Option<String> {
        let idx = Self::charge_index(charge)?;
        let ch = self.charges.get_mut(idx)?;
        if ch.disputed || amount <= 0 || ch.refunded + amount > ch.amount {
            return None;
        }
        ch.refunded += amount;
        let id = format!("re_sim_{}", self.refunds);
        self.refunds += 1;
        self.schedule(
            at,
            WebhookKind::RefundCreated {
                refund: id.clone(),
                charge: charge.to_string(),
                amount,
                at,
            },
        );
        Some(id)
    }
}

impl PaymentProvider for SimProvider {
    fn create_customer(&mut self, req: &CreateCustomer) -> Result<CustomerRef, ProviderError> {
        let n = match self.customer_keys.get(&req.idempotency_key) {
            Some(n) => *n,
            None => {
                self.customers.push(None);
                let n = self.customers.len() - 1;
                self.customer_keys.insert(req.idempotency_key.clone(), n);
                n
            }
        };
        Ok(CustomerRef(format!("cus_sim_{n}")))
    }

    fn attach_payment_method(
        &mut self,
        customer: &CustomerRef,
        method: &PaymentMethodInput,
    ) -> Result<PaymentMethodRef, ProviderError> {
        let idx: usize = customer
            .0
            .strip_prefix("cus_sim_")
            .and_then(|s| s.parse().ok())
            .filter(|i| *i < self.customers.len())
            .ok_or_else(|| ProviderError::new("resource_missing", "no such customer"))?;
        if !self.cards.contains_key(&method.token) {
            return Err(ProviderError::new(
                "resource_missing",
                "no such payment method",
            ));
        }
        self.customers[idx] = Some(method.token.clone());
        Ok(PaymentMethodRef(method.token.clone()))
    }

    fn charge(&mut self, req: &ChargeRequest) -> Result<ChargeOutcome, ProviderError> {
        if let Some((customer, amount, prev)) = self.charge_keys.get(&req.idempotency_key) {
            // As Stripe does: a key belongs to one request.
            if (customer, *amount) != (&req.customer.0, req.amount.amount) {
                return Err(ProviderError::new(
                    "idempotency_error",
                    "this key was used for a different charge",
                ));
            }
            return Ok(prev.clone());
        }
        self.advance(req.at);
        self.charge_attempts += 1;
        // As Stripe does: below the currency's minimum there is no charge.
        if req.amount.amount < req.amount.currency.minimum_charge() {
            return Err(ProviderError::new(
                "amount_too_small",
                "amount is below the smallest possible charge",
            ));
        }
        let idx: usize = req
            .customer
            .0
            .strip_prefix("cus_sim_")
            .and_then(|s| s.parse().ok())
            .filter(|i| *i < self.customers.len())
            .ok_or_else(|| ProviderError::new("resource_missing", "no such customer"))?;
        let outcome = match &self.customers[idx] {
            None => ChargeOutcome::Declined {
                code: "no_payment_method".to_string(),
            },
            Some(token) => match self.cards[token].decline_code(req.at) {
                Some(code) => ChargeOutcome::Declined {
                    code: code.to_string(),
                },
                None => {
                    let fee = mul_div(
                        req.amount.amount,
                        self.config.fee_bps,
                        BPS,
                        Rounding::HalfUp,
                    ) + self.config.fee_fixed;
                    self.charges.push(SimCharge {
                        amount: req.amount.amount,
                        at: req.at,
                        refunded: 0,
                        disputed: false,
                    });
                    ChargeOutcome::Succeeded {
                        charge: format!("ch_sim_{}", self.charges.len() - 1),
                        fee,
                    }
                }
            },
        };
        self.charge_keys.insert(
            req.idempotency_key.clone(),
            (req.customer.0.clone(), req.amount.amount, outcome.clone()),
        );
        Ok(outcome)
    }

    fn refund(&mut self, req: &RefundRequest) -> Result<String, ProviderError> {
        if let Some(prev) = self.refund_keys.get(&req.idempotency_key) {
            return Ok(prev.clone());
        }
        self.advance(req.at);
        let idx = Self::charge_index(&req.charge)
            .filter(|i| *i < self.charges.len())
            .ok_or_else(|| ProviderError::new("resource_missing", "no such charge"))?;
        let ch = &mut self.charges[idx];
        if ch.disputed {
            return Err(ProviderError::new(
                "charge_disputed",
                "charge has been disputed",
            ));
        }
        if req.amount.amount <= 0 || ch.refunded + req.amount.amount > ch.amount {
            return Err(ProviderError::new(
                "amount_too_large",
                "refund exceeds charge",
            ));
        }
        ch.refunded += req.amount.amount;
        let id = format!("re_sim_{}", self.refunds);
        self.refunds += 1;
        self.refund_keys
            .insert(req.idempotency_key.clone(), id.clone());
        Ok(id)
    }

    fn payout(&mut self, req: &PayoutRequest) -> Result<String, ProviderError> {
        if let Some(prev) = self.payout_keys.get(&req.idempotency_key) {
            return Ok(prev.clone());
        }
        self.advance(req.at);
        self.payouts += 1;
        let id = format!("po_sim_{}", self.payouts - 1);
        self.payout_keys
            .insert(req.idempotency_key.clone(), id.clone());
        Ok(id)
    }
}
