//! The payment-provider boundary.
//!
//! The engine decides *what* to charge and *when*; a [`PaymentProvider`] moves
//! the money. Two implementations ship: [`crate::sim::SimProvider`], a
//! deterministic stand-in for Stripe test clocks, and (behind the `stripe`
//! cargo feature) a skeleton `StripeProvider`.

use crate::money::Money;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// The provider's handle for a customer (Stripe: `cus_...`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CustomerRef(pub String);

/// The provider's handle for a payment method (Stripe: `pm_...`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PaymentMethodRef(pub String);

/// A hard provider failure (network, auth, malformed request) as opposed to a
/// card decline, which is a normal [`ChargeOutcome`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderError {
    pub code: String,
    pub message: String,
    /// The request may or may not have taken effect: no answer, a timeout, a
    /// 5xx. The money may have moved, so the attempt must not be treated as
    /// failed; the same command has to be run again with the same keys. See
    /// [`crate::Engine::interrupted`].
    #[serde(default)]
    pub outcome_unknown: bool,
}

impl ProviderError {
    /// The provider refused: nothing happened there.
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        ProviderError {
            code: code.to_string(),
            message: message.into(),
            outcome_unknown: false,
        }
    }
    /// It is not known whether the request took effect.
    pub fn unknown(code: &str, message: impl Into<String>) -> Self {
        ProviderError {
            outcome_unknown: true,
            ..ProviderError::new(code, message)
        }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Create a customer. `reference` is the engine's opaque member reference; it
/// carries no personal data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCustomer {
    pub reference: String,
    /// Stable per member: asking again returns the same customer.
    pub idempotency_key: String,
}

/// A tokenised payment method (Stripe: a `pm_...` id from Elements/Checkout).
/// Card numbers never reach this crate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentMethodInput {
    pub token: String,
}

/// Charge the customer's default payment method, off-session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChargeRequest {
    pub customer: CustomerRef,
    pub amount: Money,
    /// The engine's clock at the time of the attempt. The simulated provider
    /// evaluates card behaviour at this instant; a real provider ignores it.
    pub at: Timestamp,
    /// Stable per attempt: a replayed attempt must not charge twice.
    pub idempotency_key: String,
    pub description: String,
}

/// Result of a charge attempt that reached the card network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChargeOutcome {
    Succeeded {
        /// Provider charge id (Stripe: `ch_...` / `pi_...`).
        charge: String,
        /// The processor's fee for this charge, in the charge currency.
        fee: i64,
    },
    Declined {
        code: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefundRequest {
    pub charge: String,
    pub amount: Money,
    pub at: Timestamp,
    pub idempotency_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayoutRequest {
    /// The tenant's connected-account reference.
    pub account: String,
    pub amount: Money,
    pub at: Timestamp,
    pub idempotency_key: String,
}

/// Everything the engine needs from a payment processor.
///
/// Every request except attaching a payment method (which is naturally
/// repeatable) carries an idempotency key. An implementation must answer a
/// repeated key with the first answer and must never move money twice for it.
/// Stripe forgets keys once they are 24 hours old and asks callers not to
/// retry an unknown outcome after that
/// (<https://docs.stripe.com/error-low-level#idempotency>), so whoever drives
/// the engine must stop retrying in time.
pub trait PaymentProvider {
    fn create_customer(&mut self, req: &CreateCustomer) -> Result<CustomerRef, ProviderError>;
    /// Attach a payment method and make it the customer's default.
    fn attach_payment_method(
        &mut self,
        customer: &CustomerRef,
        method: &PaymentMethodInput,
    ) -> Result<PaymentMethodRef, ProviderError>;
    fn charge(&mut self, req: &ChargeRequest) -> Result<ChargeOutcome, ProviderError>;
    /// Refund part or all of a charge. Returns the provider refund id.
    fn refund(&mut self, req: &RefundRequest) -> Result<String, ProviderError>;
    /// Pay out part of the tenant's balance. Returns the provider payout id.
    fn payout(&mut self, req: &PayoutRequest) -> Result<String, ProviderError>;
}

/// An asynchronous fact reported by the provider (Stripe webhook events).
///
/// Events may arrive late, twice, or out of order. Each carries the provider's
/// own event id (dedupe key) and the instant the fact happened; the engine
/// books it at that instant, not at arrival time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookEvent {
    pub id: String,
    pub kind: WebhookKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookKind {
    /// Stripe `refund.created` / `charge.refunded`: a refund exists on a
    /// charge. If the engine issued it itself this is a no-op.
    RefundCreated {
        refund: String,
        charge: String,
        amount: i64,
        at: Timestamp,
    },
    /// Stripe `charge.dispute.created`: `amount` and `fee` were withdrawn.
    DisputeOpened {
        dispute: String,
        charge: String,
        amount: i64,
        fee: i64,
        at: Timestamp,
    },
    /// Stripe `charge.dispute.closed`. `fee_returned` is the part of the
    /// dispute fee the processor gives back (0 unless won and the processor
    /// returns it).
    DisputeClosed {
        dispute: String,
        won: bool,
        fee_returned: i64,
        at: Timestamp,
    },
}
