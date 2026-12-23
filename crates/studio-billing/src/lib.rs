//! Emerald Studio billing: subscriptions, rentals and an integer-cent ledger,
//! driven by a payment-provider trait and a simulated clock.
//!
//! See `README.md` for the public API, the rules implemented and how to run
//! the checks.

pub mod engine;
pub mod ids;
pub mod ledger;
pub mod model;
pub mod money;
pub mod provider;
pub mod scenario;
pub mod sim;
pub mod store;
#[cfg(feature = "stripe")]
pub mod stripe;
pub mod time;

pub use engine::{
    AccessBasis, BillingError, BillingState, CancelMode, Engine, ImportOptions, IngestResult,
    NewCoupon, NewPlan, NewProduct, SubscribeOptions,
};
pub use ids::*;
pub use ledger::{Account, Ledger, Transaction, TxKind};
pub use model::*;
pub use money::{Currency, Money, Rounding};
pub use provider::{PaymentProvider, WebhookEvent, WebhookKind};
pub use sim::{SimCard, SimConfig, SimProvider};
pub use store::Table;
pub use time::{Anchor, DAY, HOUR, Timestamp};
