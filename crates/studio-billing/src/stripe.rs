//! SKELETON — NOT EXERCISED AGAINST STRIPE.
//!
//! This module maps the engine's [`PaymentProvider`] calls onto real Stripe
//! API requests. It builds the requests and reads the responses, but it
//! contains no HTTP client and no key: the server supplies a
//! [`StripeTransport`] that signs and sends each [`StripeRequest`] (with the
//! secret key from its own environment, never from a committed file).
//!
//! Nothing here has been run against the live or test-mode API. The request
//! shapes follow the public API reference as read on 2026-12-22; before
//! relying on them, run the scenarios in `tests/` against a Stripe test clock
//! (`create_test_clock` / `advance_test_clock`) with a test key and compare
//! the invoices Stripe produces with the engine's.
//!
//! Two ways of using Stripe are sketched:
//!
//! 1. **Engine as system of record (the default path).** The engine computes
//!    every invoice; Stripe only moves money: `PaymentIntent`s confirmed
//!    off-session, `Refund`s, `Payout`s. This is what the
//!    [`PaymentProvider`] impl does.
//! 2. **Parity check against Stripe Billing.** [`subscription_request`] builds
//!    the equivalent Billing `Subscription` (trial end, billing-cycle anchor,
//!    coupon, pause) so the same account can be replayed on a test clock and
//!    Stripe's invoices compared with the engine's.

use crate::money::Money;
use crate::provider::*;
use crate::time::Timestamp;
use serde_json::Value;

/// One HTTPS request to `https://api.stripe.com`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StripeRequest {
    pub method: &'static str,
    /// Path starting with `/v1/`.
    pub path: String,
    /// `application/x-www-form-urlencoded` body, unencoded.
    pub form: Vec<(String, String)>,
    /// Sent as the `Idempotency-Key` header.
    pub idempotency_key: Option<String>,
    /// Sent as the `Stripe-Account` header (a tenant's connected account).
    pub stripe_account: Option<String>,
}

impl StripeRequest {
    fn post(path: impl Into<String>) -> Self {
        StripeRequest {
            method: "POST",
            path: path.into(),
            form: Vec::new(),
            idempotency_key: None,
            stripe_account: None,
        }
    }
    fn field(mut self, k: &str, v: impl ToString) -> Self {
        self.form.push((k.to_string(), v.to_string()));
        self
    }
    fn key(mut self, k: &str) -> Self {
        self.idempotency_key = Some(k.to_string());
        self
    }
}

/// Sends a request and returns the decoded JSON body. For HTTP 402 (card
/// errors) return the body (`{"error": {...}}`) as `Ok`; use `Err` only for
/// transport or auth failures. No answer, a timeout, 409, 429 and any 5xx
/// must be [`ProviderError::unknown`]: the charge may have happened. Stripe
/// replays a 500 under the same key for good, so an outcome that stays unknown
/// has to be looked up (the key is also sent as `metadata[charge_key]`).
pub trait StripeTransport {
    fn send(&mut self, req: &StripeRequest) -> Result<Value, ProviderError>;
}

/// The transport used when none is configured: every call fails.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoTransport;

impl StripeTransport for NoTransport {
    fn send(&mut self, _req: &StripeRequest) -> Result<Value, ProviderError> {
        Err(ProviderError::new(
            "not_configured",
            "StripeProvider has no transport; supply one with a key from the environment",
        ))
    }
}

/// Skeleton Stripe provider. See the module documentation.
#[derive(Clone, Debug)]
pub struct StripeProvider<T: StripeTransport> {
    pub transport: T,
    /// Attach new customers to this test clock (`clock_...`), test mode only.
    pub test_clock: Option<String>,
}

fn id_of(v: &Value) -> Result<String, ProviderError> {
    if let Some(err) = v.get("error") {
        return Err(ProviderError::new(
            err.get("code")
                .and_then(Value::as_str)
                .unwrap_or("stripe_error"),
            err.get("message").and_then(Value::as_str).unwrap_or(""),
        ));
    }
    v.get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ProviderError::unknown("bad_response", "response has no id"))
}

/// `POST /v1/test_helpers/test_clocks` — create a test clock frozen at `at`.
pub fn create_test_clock(at: Timestamp) -> StripeRequest {
    StripeRequest::post("/v1/test_helpers/test_clocks").field("frozen_time", at.0)
}

/// `POST /v1/test_helpers/test_clocks/{id}/advance` — move a test clock.
pub fn advance_test_clock(clock: &str, to: Timestamp) -> StripeRequest {
    StripeRequest::post(format!("/v1/test_helpers/test_clocks/{clock}/advance"))
        .field("frozen_time", to.0)
}

/// How an engine subscription maps to a Stripe Billing subscription.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscriptionMapping {
    pub customer: String,
    pub price: String,
    /// Free trial: Stripe bills first at this instant and anchors there.
    pub trial_end: Option<Timestamp>,
    /// Imported subscription: first charge exactly here, nothing before
    /// (`billing_cycle_anchor` + `proration_behavior=none`). Stripe requires
    /// the anchor to be at most one billing period in the future; an import
    /// further out must use `trial_end` instead.
    pub first_charge_at: Option<Timestamp>,
    pub coupon: Option<String>,
    pub cancel_at_period_end: bool,
    /// Engine "paused": `pause_collection[behavior]=void`.
    pub paused: bool,
}

/// `POST /v1/subscriptions` for a [`SubscriptionMapping`].
pub fn subscription_request(m: &SubscriptionMapping, idempotency_key: &str) -> StripeRequest {
    let mut r = StripeRequest::post("/v1/subscriptions")
        .field("customer", &m.customer)
        .field("items[0][price]", &m.price)
        .field("payment_behavior", "error_if_incomplete")
        .key(idempotency_key);
    if let Some(t) = m.trial_end {
        r = r.field("trial_end", t.0);
    }
    if let Some(t) = m.first_charge_at {
        r = r
            .field("billing_cycle_anchor", t.0)
            .field("proration_behavior", "none");
    }
    if let Some(c) = &m.coupon {
        r = r.field("discounts[0][coupon]", c);
    }
    if m.cancel_at_period_end {
        r = r.field("cancel_at_period_end", "true");
    }
    if m.paused {
        r = r.field("pause_collection[behavior]", "void");
    }
    r
}

/// Translate a decoded Stripe webhook event into the engine's shape. Returns
/// `None` for event types the engine does not consume. Verify the
/// `Stripe-Signature` header before calling this; that needs the endpoint
/// secret and is the server's job.
pub fn parse_webhook(event: &Value) -> Option<WebhookEvent> {
    let id = event.get("id")?.as_str()?.to_string();
    let obj = event.get("data")?.get("object")?;
    let ts = |v: &Value, k: &str| v.get(k).and_then(Value::as_i64).map(Timestamp);
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let created = ts(event, "created")?;
    let kind = match event.get("type")?.as_str()? {
        "refund.created" => WebhookKind::RefundCreated {
            refund: s(obj, "id")?,
            charge: s(obj, "charge")?,
            amount: obj.get("amount")?.as_i64()?,
            at: ts(obj, "created")?,
        },
        "charge.dispute.created" => {
            // The withdrawn amount and fee are on the dispute's first balance
            // transaction (negative net); fall back to the dispute amount.
            let bt = obj.get("balance_transactions").and_then(|b| b.get(0));
            WebhookKind::DisputeOpened {
                dispute: s(obj, "id")?,
                charge: s(obj, "charge")?,
                amount: obj.get("amount")?.as_i64()?,
                fee: bt
                    .and_then(|b| b.get("fee"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                at: ts(obj, "created")?,
            }
        }
        "charge.dispute.closed" => {
            let won = obj.get("status")?.as_str()? == "won";
            WebhookKind::DisputeClosed {
                dispute: s(obj, "id")?,
                won,
                // Whether Stripe returns the dispute fee on a win depends on
                // the account's region and pricing; the server must read it
                // from the reversal balance transaction. Unknown here: 0.
                fee_returned: 0,
                at: created,
            }
        }
        _ => return None,
    };
    Some(WebhookEvent { id, kind })
}

impl<T: StripeTransport> StripeProvider<T> {
    pub fn new(transport: T) -> Self {
        StripeProvider {
            transport,
            test_clock: None,
        }
    }

    /// The PaymentIntent request behind [`PaymentProvider::charge`].
    pub fn charge_request(req: &ChargeRequest) -> StripeRequest {
        StripeRequest::post("/v1/payment_intents")
            .field("amount", req.amount.amount)
            .field("currency", req.amount.currency.code())
            .field("customer", &req.customer.0)
            .field("confirm", "true")
            .field("off_session", "true")
            .field("description", &req.description)
            .field("metadata[charge_key]", &req.idempotency_key)
            .field("expand[]", "latest_charge.balance_transaction")
            .key(&req.idempotency_key)
    }

    fn money_fields(r: StripeRequest, m: Money) -> StripeRequest {
        r.field("amount", m.amount)
            .field("currency", m.currency.code())
    }
}

impl<T: StripeTransport> PaymentProvider for StripeProvider<T> {
    fn create_customer(&mut self, req: &CreateCustomer) -> Result<CustomerRef, ProviderError> {
        let mut r = StripeRequest::post("/v1/customers")
            .field("metadata[member_ref]", &req.reference)
            .key(&req.idempotency_key);
        if let Some(clock) = &self.test_clock {
            r = r.field("test_clock", clock);
        }
        Ok(CustomerRef(id_of(&self.transport.send(&r)?)?))
    }

    fn attach_payment_method(
        &mut self,
        customer: &CustomerRef,
        method: &PaymentMethodInput,
    ) -> Result<PaymentMethodRef, ProviderError> {
        let attach = StripeRequest::post(format!("/v1/payment_methods/{}/attach", method.token))
            .field("customer", &customer.0);
        id_of(&self.transport.send(&attach)?)?;
        let default = StripeRequest::post(format!("/v1/customers/{}", customer.0))
            .field("invoice_settings[default_payment_method]", &method.token);
        id_of(&self.transport.send(&default)?)?;
        Ok(PaymentMethodRef(method.token.clone()))
    }

    fn charge(&mut self, req: &ChargeRequest) -> Result<ChargeOutcome, ProviderError> {
        let v = self.transport.send(&Self::charge_request(req))?;
        if let Some(err) = v.get("error") {
            let code = err
                .get("decline_code")
                .or_else(|| err.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("card_declined");
            if err.get("type").and_then(Value::as_str) == Some("card_error") {
                return Ok(ChargeOutcome::Declined {
                    code: code.to_string(),
                });
            }
            return Err(ProviderError::new(code, "payment intent failed"));
        }
        if v.get("status").and_then(Value::as_str) != Some("succeeded") {
            // requires_action (3-D Secure) and friends: not collectable
            // off-session; the member has to come back and pay.
            return Ok(ChargeOutcome::Declined {
                code: v
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
            });
        }
        let charge = v
            .get("latest_charge")
            .ok_or_else(|| ProviderError::unknown("bad_response", "no latest_charge"))?;
        Ok(ChargeOutcome::Succeeded {
            charge: id_of(charge)?,
            fee: charge
                .get("balance_transaction")
                .and_then(|b| b.get("fee"))
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    ProviderError::unknown("bad_response", "no balance transaction fee")
                })?,
        })
    }

    fn refund(&mut self, req: &RefundRequest) -> Result<String, ProviderError> {
        let r = StripeRequest::post("/v1/refunds")
            .field("charge", &req.charge)
            .field("amount", req.amount.amount)
            .key(&req.idempotency_key);
        id_of(&self.transport.send(&r)?)
    }

    fn payout(&mut self, req: &PayoutRequest) -> Result<String, ProviderError> {
        let mut r = Self::money_fields(StripeRequest::post("/v1/payouts"), req.amount)
            .key(&req.idempotency_key);
        r.stripe_account = Some(req.account.clone());
        id_of(&self.transport.send(&r)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::money::Money;
    use serde_json::json;

    struct Canned(Vec<StripeRequest>, Vec<Value>);
    impl StripeTransport for Canned {
        fn send(&mut self, req: &StripeRequest) -> Result<Value, ProviderError> {
            self.0.push(req.clone());
            Ok(self.1.remove(0))
        }
    }

    fn charge_req() -> ChargeRequest {
        ChargeRequest {
            customer: CustomerRef("cus_1".into()),
            amount: Money::usd(1999),
            at: Timestamp(0),
            idempotency_key: "inv-1-attempt-0".into(),
            description: "invoice 1".into(),
        }
    }

    #[test]
    fn no_transport_refuses() {
        let mut p = StripeProvider::new(NoTransport);
        assert_eq!(p.charge(&charge_req()).unwrap_err().code, "not_configured");
    }

    #[test]
    fn charge_maps_to_payment_intent() {
        let ok = json!({"status": "succeeded", "latest_charge": {"id": "ch_1", "balance_transaction": {"fee": 88}}});
        let declined = json!({"error": {"type": "card_error", "code": "card_declined", "decline_code": "insufficient_funds"}});
        let mut p = StripeProvider::new(Canned(Vec::new(), vec![ok, declined]));
        assert_eq!(
            p.charge(&charge_req()).unwrap(),
            ChargeOutcome::Succeeded {
                charge: "ch_1".into(),
                fee: 88
            }
        );
        assert_eq!(
            p.charge(&charge_req()).unwrap(),
            ChargeOutcome::Declined {
                code: "insufficient_funds".into()
            }
        );
        let sent = &p.transport.0[0];
        assert_eq!(sent.path, "/v1/payment_intents");
        assert_eq!(sent.idempotency_key.as_deref(), Some("inv-1-attempt-0"));
        assert!(sent.form.contains(&("off_session".into(), "true".into())));
        assert!(sent.form.contains(&("amount".into(), "1999".into())));
    }

    #[test]
    fn import_maps_to_anchor_without_proration() {
        let r = subscription_request(
            &SubscriptionMapping {
                customer: "cus_1".into(),
                price: "price_1".into(),
                first_charge_at: Some(Timestamp(1_740_000_000)),
                ..Default::default()
            },
            "k",
        );
        assert!(
            r.form
                .contains(&("billing_cycle_anchor".into(), "1740000000".into()))
        );
        assert!(
            r.form
                .contains(&("proration_behavior".into(), "none".into()))
        );
        assert_eq!(
            advance_test_clock("clock_1", Timestamp(5)).path,
            "/v1/test_helpers/test_clocks/clock_1/advance"
        );
    }

    #[test]
    fn webhook_mapping() {
        let ev = json!({"id": "evt_1", "type": "charge.dispute.closed", "created": 50,
            "data": {"object": {"id": "dp_1", "status": "lost", "charge": "ch_1"}}});
        assert_eq!(
            parse_webhook(&ev),
            Some(WebhookEvent {
                id: "evt_1".into(),
                kind: WebhookKind::DisputeClosed {
                    dispute: "dp_1".into(),
                    won: false,
                    fee_returned: 0,
                    at: Timestamp(50)
                }
            })
        );
        assert_eq!(
            parse_webhook(
                &json!({"id": "evt_2", "type": "ping", "created": 1, "data": {"object": {}}})
            ),
            None
        );
    }
}
