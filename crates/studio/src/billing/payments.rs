//! Which payment provider this deployment uses.
//!
//! [`Payments`] is what the server needs from one: a
//! [`studio_billing::PaymentProvider`] for a tenant, and how its payment
//! methods are named. The only one that exists is [`TestPayments`], the
//! engine's simulator. A Stripe implementation would wrap
//! `studio_billing::stripe::StripeProvider` with an HTTP transport and a key
//! from the environment, and be chosen in `Billing::new`.

use crate::ids::TenantId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use studio_billing::provider::*;
use studio_billing::{DAY, SimCard, SimConfig, SimProvider, Timestamp};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum PaymentsChoice {
    /// No checkout. Members and staff are told so.
    #[default]
    None,
    /// The simulated provider, in "test mode". Dev and demo only.
    Test,
}

/// A payment method the storefront may offer without a provider's own form.
#[derive(Clone, Debug, Serialize)]
pub struct TestCard {
    pub token: &'static str,
    pub label: &'static str,
}

pub trait Payments: Send + Sync {
    /// True only if no real money can move. The pages say "test mode" then.
    fn is_test(&self) -> bool;
    /// The provider, for one tenant. Its customers and charges must not be
    /// reachable from another tenant's.
    fn provider(&self, tenant: &TenantId) -> Result<Box<dyn PaymentProvider + Send>, String>;
    /// Turn what a browser sent into a payment-method token, or refuse it.
    /// Must refuse anything that could be a card number.
    fn accept(&self, sent: &str, at: Timestamp) -> Option<String>;
    /// How a stored payment method is shown to its owner.
    fn describe(&self, method: &str) -> String;
    /// How long the provider remembers idempotency keys. An interrupted
    /// command older than this is not run again: that could charge twice.
    fn key_lifetime_secs(&self) -> Option<i64>;
    /// Renewals per transaction. Small for a provider that takes a network
    /// round trip per charge, so that a member's own command is not kept
    /// waiting long.
    fn batch(&self) -> i64;
}

/// One call to the simulator, as logged.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Call {
    Customer(CreateCustomer),
    Attach(CustomerRef, PaymentMethodInput),
    Charge(ChargeRequest),
    Refund(RefundRequest),
    Payout(PayoutRequest),
    Card(String, SimCard),
    Dispute(String, Timestamp, Option<(Timestamp, bool)>),
    Advance(Timestamp),
}

/// The engine's simulator behaving like an outside service: what it did stays
/// done if this server crashes. Every call is appended to a log before it is
/// answered, and the log is played back on opening.
pub struct LoggedSim {
    sim: SimProvider,
    log: std::fs::File,
}

/// Tokens carry how the card behaves: `pm_test_<kind>_<attached at>`.
fn card_for(token: &str) -> Option<SimCard> {
    let (kind, at) = token.strip_prefix("pm_test_")?.rsplit_once('_')?;
    let at = Timestamp(at.parse().ok()?);
    Some(match kind {
        "ok" => SimCard::good(),
        "declined" => SimCard {
            expires_at: None,
            decline_windows: vec![(Timestamp(i64::MIN), Timestamp(i64::MAX))],
        },
        // Declines from tomorrow for five weeks: a monthly renewal
        // (day 28 to 31) and the first retry (3 days later) fail, the second
        // retry (5 days after that) succeeds.
        "recovers" => SimCard {
            expires_at: None,
            decline_windows: vec![(at.plus_secs(DAY), at.plus_secs(35 * DAY + DAY / 2))],
        },
        "expires" => SimCard {
            expires_at: Some(at.plus_secs(DAY)),
            decline_windows: Vec::new(),
        },
        _ => return None,
    })
}

impl LoggedSim {
    fn open(path: &Path) -> std::io::Result<Self> {
        let mut sim = SimProvider::new(SimConfig::default());
        let text = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        // A last line without its newline was never answered.
        let whole = text.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        for line in text[..whole].split(|b| *b == b'\n') {
            if !line.is_empty() {
                let call: Call = serde_json::from_slice(line).map_err(std::io::Error::other)?;
                Self::apply(&mut sim, &call);
            }
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        log.set_len(whole as u64)?;
        Ok(LoggedSim { sim, log })
    }

    fn apply(sim: &mut SimProvider, call: &Call) {
        match call.clone() {
            Call::Customer(r) => drop(sim.create_customer(&r)),
            Call::Attach(c, m) => {
                if let Some(card) = card_for(&m.token) {
                    sim.register_card(&m.token, card);
                }
                drop(sim.attach_payment_method(&c, &m));
            }
            Call::Charge(r) => drop(sim.charge(&r)),
            Call::Refund(r) => drop(sim.refund(&r)),
            Call::Payout(r) => drop(sim.payout(&r)),
            Call::Card(token, card) => sim.register_card(&token, card),
            Call::Dispute(c, at, close) => drop(sim.open_dispute(&c, at, close)),
            Call::Advance(to) => sim.advance(to),
        }
    }

    fn note(&mut self, call: &Call) -> Result<(), ProviderError> {
        let mut line = serde_json::to_vec(call)
            .map_err(|e| ProviderError::new("test_provider", e.to_string()))?;
        line.push(b'\n');
        self.log
            .write_all(&line)
            .map_err(|e| ProviderError::unknown("test_provider", e.to_string()))
    }

    pub fn sim(&self) -> &SimProvider {
        &self.sim
    }

    /// Tests: a card with any behaviour.
    pub fn register_card(&mut self, token: &str, card: SimCard) {
        let _ = self.note(&Call::Card(token.into(), card.clone()));
        self.sim.register_card(token, card);
    }

    /// Tests: a cardholder disputes a charge.
    pub fn open_dispute(
        &mut self,
        charge: &str,
        at: Timestamp,
        close: Option<(Timestamp, bool)>,
    ) -> bool {
        let _ = self.note(&Call::Dispute(charge.into(), at, close));
        self.sim.open_dispute(charge, at, close).is_ok()
    }

    /// Tests: webhook events up to `to`. After a reopen everything since the
    /// beginning is sent again, as a provider may.
    pub fn events(&mut self, to: Timestamp) -> Vec<WebhookEvent> {
        let _ = self.note(&Call::Advance(to));
        self.sim.advance(to);
        self.sim.drain_events()
    }
}

type Shared = Arc<Mutex<LoggedSim>>;

fn locked(s: &Shared) -> MutexGuard<'_, LoggedSim> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

struct SharedSim(Shared);

impl PaymentProvider for SharedSim {
    fn create_customer(&mut self, r: &CreateCustomer) -> Result<CustomerRef, ProviderError> {
        let mut s = locked(&self.0);
        s.note(&Call::Customer(r.clone()))?;
        s.sim.create_customer(r)
    }
    fn attach_payment_method(
        &mut self,
        c: &CustomerRef,
        m: &PaymentMethodInput,
    ) -> Result<PaymentMethodRef, ProviderError> {
        let mut s = locked(&self.0);
        s.note(&Call::Attach(c.clone(), m.clone()))?;
        if let Some(card) = card_for(&m.token) {
            s.sim.register_card(&m.token, card);
        }
        s.sim.attach_payment_method(c, m)
    }
    fn charge(&mut self, r: &ChargeRequest) -> Result<ChargeOutcome, ProviderError> {
        let mut s = locked(&self.0);
        s.note(&Call::Charge(r.clone()))?;
        s.sim.charge(r)
    }
    fn refund(&mut self, r: &RefundRequest) -> Result<String, ProviderError> {
        let mut s = locked(&self.0);
        s.note(&Call::Refund(r.clone()))?;
        s.sim.refund(r)
    }
    fn payout(&mut self, r: &PayoutRequest) -> Result<String, ProviderError> {
        let mut s = locked(&self.0);
        s.note(&Call::Payout(r.clone()))?;
        s.sim.payout(r)
    }
}

/// The simulated provider: one simulator and one log file per tenant.
pub struct TestPayments {
    dir: PathBuf,
    sims: Mutex<HashMap<String, Shared>>,
}

pub const TEST_CARDS: &[TestCard] = &[
    TestCard {
        token: "test_ok",
        label: "Test card that always works",
    },
    TestCard {
        token: "test_recovers",
        label: "Test card that works now, fails at the next renewal, then recovers",
    },
    TestCard {
        token: "test_expires",
        label: "Test card that works now and fails from tomorrow on",
    },
    TestCard {
        token: "test_declined",
        label: "Test card that is always declined",
    },
];

impl TestPayments {
    pub fn new(dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        Ok(TestPayments {
            dir,
            sims: Mutex::new(HashMap::new()),
        })
    }

    pub fn sim(&self, tenant: &TenantId) -> Result<Shared, String> {
        let mut m = self.sims.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = m.get(tenant.as_str()) {
            return Ok(s.clone());
        }
        // Tenant ids are server-made and safe as file names; check anyway.
        if !crate::ids::is_safe_id(tenant.as_str()) {
            return Err("tenant id".into());
        }
        let path = self.dir.join(format!("{}.jsonl", tenant.as_str()));
        let s = Arc::new(Mutex::new(
            LoggedSim::open(&path).map_err(|e| e.to_string())?,
        ));
        m.insert(tenant.as_str().to_string(), s.clone());
        Ok(s)
    }
}

impl Payments for TestPayments {
    fn is_test(&self) -> bool {
        true
    }
    fn provider(&self, tenant: &TenantId) -> Result<Box<dyn PaymentProvider + Send>, String> {
        Ok(Box::new(SharedSim(self.sim(tenant)?)))
    }
    fn accept(&self, sent: &str, at: Timestamp) -> Option<String> {
        let card = TEST_CARDS.iter().find(|c| c.token == sent)?;
        Some(format!("pm_{}_{}", card.token, at.0))
    }
    fn describe(&self, method: &str) -> String {
        TEST_CARDS
            .iter()
            .find(|c| {
                method
                    .strip_prefix("pm_")
                    .and_then(|m| m.rsplit_once('_'))
                    .is_some_and(|(kind, _)| kind == c.token)
            })
            .map(|c| c.label)
            .unwrap_or("Test card")
            .to_string()
    }
    fn key_lifetime_secs(&self) -> Option<i64> {
        None
    }
    fn batch(&self) -> i64 {
        50
    }
}

/// What stands in when no provider is configured. Renewals still run, so that
/// members without a card are visible as such; nothing can be collected. If
/// somebody does have a payment method (the provider was taken out of the
/// configuration), their charge is held, not failed.
pub struct NoPayments;

fn unavailable() -> ProviderError {
    ProviderError::unknown("payments_unavailable", "no payment provider is configured")
}

impl PaymentProvider for NoPayments {
    fn create_customer(&mut self, _: &CreateCustomer) -> Result<CustomerRef, ProviderError> {
        Err(unavailable())
    }
    fn attach_payment_method(
        &mut self,
        _: &CustomerRef,
        _: &PaymentMethodInput,
    ) -> Result<PaymentMethodRef, ProviderError> {
        Err(unavailable())
    }
    fn charge(&mut self, _: &ChargeRequest) -> Result<ChargeOutcome, ProviderError> {
        Err(unavailable())
    }
    fn refund(&mut self, _: &RefundRequest) -> Result<String, ProviderError> {
        Err(unavailable())
    }
    fn payout(&mut self, _: &PayoutRequest) -> Result<String, ProviderError> {
        Err(unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_listed_test_cards_are_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let p = TestPayments::new(dir.path().join("sim")).unwrap();
        let at = Timestamp(1_000_000);
        for c in TEST_CARDS {
            let token = p.accept(c.token, at).unwrap();
            assert!(card_for(&token).is_some(), "{token}");
            assert_eq!(p.describe(&token), c.label);
        }
        for bad in [
            "4242424242424242",
            "4242 4242 4242 4242",
            "pm_test_ok_1",
            "test_ok ",
            "",
        ] {
            assert_eq!(p.accept(bad, at), None, "{bad}");
        }
    }

    #[test]
    fn the_simulator_survives_a_restart_and_a_torn_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let charge = |key: &str| ChargeRequest {
            customer: CustomerRef("cus_sim_0".into()),
            amount: studio_billing::Money::usd(900),
            at: Timestamp(100),
            idempotency_key: key.into(),
            description: String::new(),
        };
        let open = || Arc::new(Mutex::new(LoggedSim::open(&path).unwrap()));
        let first = {
            let mut p = SharedSim(open());
            p.create_customer(&CreateCustomer {
                reference: "u".into(),
                idempotency_key: "c".into(),
            })
            .unwrap();
            let m = PaymentMethodInput {
                token: "pm_test_ok_0".into(),
            };
            p.attach_payment_method(&CustomerRef("cus_sim_0".into()), &m)
                .unwrap();
            p.charge(&charge("k")).unwrap()
        };
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"charge\":{\"cust")
            .unwrap();
        let s = open();
        let mut p = SharedSim(s.clone());
        assert_eq!(p.charge(&charge("k")).unwrap(), first);
        assert_eq!(locked(&s).sim().successful_charges(), (1, 900));
        p.charge(&charge("k2")).unwrap();
        drop((p, s));
        assert_eq!(locked(&open()).sim().successful_charges(), (2, 1800));
    }
}
