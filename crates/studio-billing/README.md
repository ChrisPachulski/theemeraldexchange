# studio-billing

The billing engine for Emerald Studio: per-tenant subscription plans, rentals
and one-off purchases, with Stripe-compatible subscription semantics and a
double-entry ledger that is exact to the cent.

It is a pure library. No network, no database, no clock of its own: every
command carries the instant it happens, and the whole state is one
serde-serialisable value (`BillingState`), which a server can also store as
rows, loading and writing only what a command touches (`src/store.rs`). Money
moves through a `PaymentProvider` trait. `crates/studio` is the server that
drives it.

Nothing in this crate has been run against Stripe. See
[What is assumed, not verified](#what-is-assumed-not-verified).

## Layout

| Path | What |
| --- | --- |
| `src/engine.rs` | `Engine`: commands, scheduler, webhooks, `can_watch` |
| `src/model.rs` | State types: tenants, plans, coupons, subscriptions, invoices, charges |
| `src/ledger.rs` | Double-entry ledger |
| `src/money.rs`, `src/time.rs` | Integer money and rounding; UTC and anchor arithmetic |
| `src/store.rs` | The state as rows: tables that may hold only some of their rows, and the difference between two states |
| `src/provider.rs` | `PaymentProvider` trait and the webhook event shape |
| `src/sim.rs` | `SimProvider`: deterministic stand-in for Stripe test clocks |
| `src/stripe.rs` | `StripeProvider` **skeleton**, behind the `stripe` cargo feature |
| `src/scenario/` | Seeded scenario generator, driver, and the end-to-end check |
| `oracle/oracle.py` | Independent reference implementation in Python |
| `oracle/mutation_check.py` | Plants bugs in the engine and checks the oracle notices |
| `tests/` | Hand-checked Stripe cases, engine rules, property tests, simulations |

## Public API a server would call

All of it is on `studio_billing::Engine`. Commands take `&mut dyn
PaymentProvider`, the instant `at: Timestamp` (UTC seconds), and an idempotency
key.

```rust
let mut engine = Engine::new(now);            // or Engine::from_state(loaded)
let tenant = engine.create_tenant(TenantConfig { currency, platform_fee, dunning, .. }, now)?;
let plan   = engine.create_plan(tenant, NewPlan { interval, amount, trial_days, access, .. }, now)?;
engine.set_plan_price(plan, new_amount, effective_at, applies_to_existing)?;
let film   = engine.create_product(tenant, NewProduct { kind: ProductKind::Rental { duration_secs }, video, amount, .. }, now)?;
let coupon = engine.create_coupon(tenant, NewCoupon { kind, duration, .. })?;

let member = engine.add_member(tenant, "opaque-ref")?;   // the provider hears of them with their first card
engine.attach_payment_method(&mut provider, member, &PaymentMethodInput { token })?;

let sub = engine.subscribe(&mut provider, member, plan, SubscribeOptions { trial_days, coupon }, at, key)?;
let sub = engine.import_subscription(&mut provider, member, plan, ImportOptions { next_renewal_at, anchor_day, coupon }, at, key)?;
engine.update_import(sub, plan, ImportOptions { .. }, at)?;       // correct it before its first charge
engine.change_plan(&mut provider, sub, other_plan, at, key)?;      // upgrade / downgrade
engine.cancel(&mut provider, sub, CancelMode::AtPeriodEnd, at, key)?;
engine.pause(&mut provider, sub, at, key)?;
engine.resume(&mut provider, sub, at, key)?;
engine.apply_coupon(&mut provider, sub, coupon, at, key)?;
engine.pay_invoice(&mut provider, invoice, at, key)?;             // member fixed their card
engine.buy(&mut provider, member, film, at, key)?;                // rental or purchase
engine.refund(&mut provider, charge, Money::usd(500), at, key)?;  // full or partial
engine.payout(&mut provider, tenant, amount, at, key)?;

engine.advance_to(&mut provider, now);        // run renewals, trial ends, retries, monthly fees
engine.ingest_webhook(event);                 // refunds and disputes reported by the provider

engine.can_watch(member, video, at);          // the entitlement query
engine.ledger(tenant)?.trial_balance();       // and .transactions(), .verify()
serde_json::to_string(engine.state())?;       // persist
```

How the server should drive it:

- Call `advance_to(now)` on a timer (a minute is plenty). Every command also
  advances the clock to its own `at` first, so a command issued on the exact
  second of a renewal sees the renewed subscription.
- Persist the state after every command and every `advance_to`: all of it, or
  `engine.state().changes_since(&before)`.
- **Record a command durably before running it, and if it was cut short run
  that same command again, at the same instant, before any other.** Provider
  calls carry keys that follow from the member's own history and the command
  (`member-<m>-sub-<i>-inv-<n>-attempt-<k>`, `buy-<key>`, `refund-<key>`), so
  the repeat finds a charge that already happened. Re-running "some command
  later" is not enough: the charge would be on nobody's books.
- After every command check `engine.interrupted()`. If it is set, the provider
  could not say whether something happened (`ProviderError::unknown`): throw
  the state away and run the command again as above. Stop after the provider's
  key lifetime (Stripe: 24 hours) and look by hand.
- Prefix idempotency keys with something per tenant; they share one namespace.
- `at` may never be earlier than the engine clock (`TimeWentBackwards`).
- A refusal by the provider (`ProviderError::new`) during a scheduled charge
  is a failed attempt, and dunning retries it under a new key.
- Member references passed to the provider must be opaque ids. No personal
  data and no card data enters this crate; payment methods are tokens.

## Rules

Every rule here is implemented twice, once in Rust and once in
`oracle/oracle.py`, and the two must agree on every simulated account.

### Money and time

- Amounts are `i64` minor units with a `Currency` (`Money`). One tenant, one
  currency. Zero-decimal currencies (JPY) are just minor units of 1. There are
  no floats in the crate.
- Every division names its rounding (`money::Rounding`: `HalfUp`, `HalfEven`,
  `Down`, `Up`) and is done in `i128` (`money::mul_div`).
- All instants are UTC seconds (`Timestamp`). There are no time zones in the
  engine; anchors are stored as a UTC day-of-month and time-of-day. A "day" in
  a trial or retry schedule is 86,400 seconds.

### Billing cycle

- The anchor is the sign-up instant, or the trial end, or the imported renewal
  date. It fixes the day of month and the time of day (and the month, for
  yearly plans).
- Period boundaries are computed from the anchor, never from the previous
  boundary: a 31st anchor bills on 28/29 February and 30 April and returns to
  the 31st whenever the month has one. A 29 February yearly anchor bills on
  28 February in common years and returns to the 29th in leap years.
- An invoice is created and collected at the boundary instant.

### Trials

- A trial creates a zero invoice at sign-up and gives access. The first real
  charge is at the trial end, which becomes the anchor. Changing plan during a
  trial swaps the plan without proration. Cancelling during a trial (either
  mode) never charges.

### Upgrades and downgrades (`create_prorations`)

- Same interval: two pending items, prorated to the second over the current
  period: a credit `-(old price net of discount) x remaining / total` and a
  debit `+(new price net of discount) x remaining / total`, each rounded
  half-up to the minor unit. They are billed on the next invoice and are not
  discounted again there.
- "Net of discount" uses the coupon active on the subscription at the moment
  of the change: `price - discount(price)`.
- Different interval (monthly to yearly or back): the anchor resets to the
  moment of the change, and one invoice is collected immediately: the credit
  for the unused time plus a full period of the new plan. If that payment
  fails the change still stands and the subscription is past due.
- A negative invoice total is not refunded: it becomes member credit
  (`Member::credit_balance`), applied automatically to the member's next
  invoices. Credit reserved by an invoice that is then voided or written off
  is given back.
- Not allowed while past due, unpaid or paused.

### Price changes

- Prices are append-only versions with an `effective_at`. New sign-ups and plan
  switches take the version in force at that instant. Existing subscribers
  keep their price unless a later version is flagged `applies_to_existing`, in
  which case they move to it at their first renewal on or after its
  `effective_at`. A price change never prorates.

### Coupons

- Percent (basis points) or fixed amount; `Once`, `Repeating { months }`,
  `Forever`. One coupon per subscription; applying a new one replaces the old.
- The discount applies to the recurring line only: percent rounds half-up;
  a fixed amount never exceeds the price and nothing carries over.
- `Repeating`: applies to invoices created before `start + months` calendar
  months. An invoice created exactly at that instant is full price.
- `Once`: applies to the first invoice that has a recurring line (the zero
  invoice that opens a trial does not use it up), and is used up when that
  invoice is finalised, even if the payment then fails.

### Amounts too small to charge

Stripe does not charge less than a minimum (0.50 USD, EUR, CAD, AUD; 0.30 GBP;
50 JPY: `Currency::minimum_charge`). When what an invoice leaves to collect,
after member credit, is above zero and below it:

- the invoice is paid, nothing is charged, and access is given;
- the amount moves to the member's balance as a debt (`credit_balance` below
  zero) and is added to the next invoice, which shows it as a negative
  `credit_applied`. The books show revenue against `CustomerCredit`;
- if that next invoice is never paid, the debt is owed again; if there is no
  next invoice it stays on the balance. It is always less than the minimum.

A rental or purchase has no next invoice, so it cannot be priced below the
minimum. A plan can.

### Cancelling, pausing

- At period end: access continues to the period end, then the subscription
  ends with no renewal. Pending prorations are collected then on one final
  invoice (one attempt, no dunning).
- Immediately: access ends at that second. No refund, no credit; an open
  invoice is voided; pending prorations are dropped.
- Pause (`pause_collection`, behaviour `void`): the paid period stays
  watchable; the cycle keeps turning, each later invoice is void, nothing is
  collected and **there is no access in a void period**. Resuming inside the
  paid period bills nothing. Resuming inside a void period starts a new cycle
  at that instant (anchor reset, a full period collected).

### Failed payments

- A member without a payment method is not sent to the provider. The attempt
  fails with `no_payment_method` and dunning runs as for a decline
  (`Engine::needs_payment_method` says so beforehand).
- `DunningPolicy { retry_days, end }`: `retry_days[i]` days after attempt `i`
  comes attempt `i + 1`. The total must be 27 days or less. While an invoice
  is unpaid the subscription is `PastDue` and gives no access. A recovered
  payment gives access from the moment it is paid; the cycle does not move.
- After the last retry: `Cancel` (subscription ends, invoice uncollectible) or
  `Unpaid` (invoice stays open, later periods are void). `pay_invoice` collects
  an open invoice on demand; coming back from `Unpaid` inside a void period
  starts a new cycle, as resume does.
- A declined first payment at sign-up means no subscription: the record is
  kept as cancelled with a void invoice, and the command returns
  `PaymentFailed`.

### Imported subscriptions

- `import_subscription` charges nothing. The member has access until
  `next_renewal_at` (the period paid for on the old platform). The first charge
  here lands exactly on `next_renewal_at`, at the plan's price, and the cycle
  follows the anchor from then on. `anchor_day` carries the original billing
  day when the known renewal date is a clamped one (anchor 31, next renewal
  28 February: then 31 March, 30 April ...). Changing plan before the first
  charge swaps the plan without proration.
- `update_import` corrects the date, billing day, plan and price of an imported
  subscription as if it had been imported that way. From the renewal instant
  on, processed or not, it is refused. It charges nothing and runs nothing.

### Rentals and purchases

- One immediate charge at the product's current price. A rental gives access
  to its video for `[paid_at, paid_at + duration)`; a purchase for good. A
  declined card buys nothing and books nothing.

### Refunds and disputes

- Refunds are full or partial; their sum can never exceed the charge. A
  disputed charge cannot be refunded. A refund changes no subscription state.
  A **full** refund revokes what the charge bought (rental, purchase or that
  subscription period) from the refund instant.
- A dispute (reported by webhook) withdraws the disputed amount and the
  dispute fee. Lost: the amount becomes a loss. Won: the amount comes back,
  and the fee only if the provider says so. What the charge bought is
  unavailable from the moment the dispute opens until it is won.

### Platform fee and processor fee

- Percent of volume: per successful charge, on the gross amount charged to the
  card, `mul_div(amount, percent_bps, 10_000, rounding)` with the tenant's
  configured `Rounding`. It is rounded per charge, never on an aggregate.
- Fixed monthly fee: at 00:00:00 UTC on the 1st of every month after the month
  the tenant was created. No proration.
- On a refund (if `refund_on_refund`): the percent fee is returned pro rata by
  a cumulative rule, `returned_so_far = mul_div(fee, refunded_so_far, amount,
  rounding)`, so any sequence of partial refunds returns exactly the whole fee
  once the charge is fully refunded, and never more.
- The processor's fee is whatever the provider reports for the charge. It is
  not returned on a refund. The platform fee is not returned on a dispute.

### Ledger

Per tenant, cash basis, signed balances (debit positive), sum always zero.

| Event | Debit | Credit |
| --- | --- | --- |
| Invoice paid | `Clearing` (amount due), `CustomerCredit` (credit applied) | `SubscriptionRevenue` (total) |
| Invoice with negative total | `SubscriptionRevenue` | `CustomerCredit` |
| Rental / purchase | `Clearing` | `RentalRevenue` / `PurchaseRevenue` |
| Fees on a charge | `ProcessorFees`, `PlatformFees` | `Clearing` |
| Refund | `Refunds`; `Clearing` (fee returned) | `Clearing`; `PlatformFees` (fee returned) |
| Dispute opened | `DisputeHold`, `DisputeFees` | `Clearing` |
| Dispute won | `Clearing` | `DisputeHold` (and `DisputeFees` if returned) |
| Dispute lost | `DisputeLosses` | `DisputeHold` |
| Monthly platform fee | `PlatformFees` | `Clearing` |
| Payout | `PaidOut` | `Clearing` |

A transaction whose debits and credits differ is refused by `Ledger::post`.
`Ledger::verify` recomputes everything from the postings.

### Idempotency and webhooks

- Each command stores its result under its idempotency key. A replay returns
  the stored result (success or failure) and touches nothing, however much
  later it arrives. The same key with a different command is
  `IdempotencyKeyReused`.
- `ingest_webhook` takes `WebhookEvent { id, kind }` with kinds
  `RefundCreated`, `DisputeOpened`, `DisputeClosed`. Duplicates are dropped by
  event id and by the id of the refund or dispute. An event about something
  not yet known (a dispute closing before the engine heard it open) is parked
  and applied when its prerequisite arrives (`parked_webhooks()` shows what is
  waiting; an event about a charge the engine never made stays there). A
  malformed event (non-positive amount) is rejected. Each fact is booked at the instant the provider says it happened,
  so the books do not depend on arrival order.

### Entitlement

`can_watch(member, video, at)` is a pure function of the state. It is true if,
at `at`:

- the member holds a rental (not expired) or purchase of the video whose
  charge stands, or
- a subscription period covers `at`, the plan held at `at` includes the video,
  and the period is a trial, an imported pre-paid period, or an invoice paid
  at or before `at` whose charge (if any) stands.

"Stands" = not fully refunded by `at`, and not under or lost to a dispute at
`at`. Periods are half-open: access ends at the exact second a period or
rental ends.

## What is assumed, not verified

Read from Stripe's documentation on 2026-12-22 (the pages are cited next to
each case in `tests/stripe_cases.rs`): month-end anchor clamping; trial end as
anchor and the zero trial invoice; proration to the second and its worked
examples (which show rounding to the nearest cent); prorations use the
discounted price and are not discounted again; interval changes reset the
anchor and bill immediately, leaving the subscription past due on failure;
`repeating` coupons apply inside a window measured from when the coupon was
applied; `once` applies to the first invoice; custom retry schedules count days
from the previous attempt; cancel-at-period-end still collects pending
prorations; an invoice below the minimum charge is marked paid and carried
(`invoice_too_small`; read 2026-12-23, with the minimums and the 24-hour life
of idempotency keys); an immediate cancel does not prorate; `pause_collection` with
`void` keeps the cycle and voids invoices; negative totals become customer
credit for the next invoice, restored when an invoice is voided.

Assumed. Each of these should be confirmed on a Stripe test clock before real
money depends on it:

1. Exact half cents round up (prorations and percent coupons). The docs only
   show rounding to the nearest cent.
2. The "discounted price" in a proration is `price - round(discount)`, then
   prorated; Stripe may prorate first and discount after, which can differ by
   a cent.
3. A fixed-amount coupon is taken off the full-period price before prorating.
4. A `once` coupon is not used up by the zero invoice that opens a trial.
5. An invoice created at exactly `start + N months` is outside a `repeating`
   coupon's window.
6. A yearly 29 February anchor bills on 28 February and returns to the 29th
   (inferred from the general anchor rule).
7. Member credit absorbed by an invoice that ends uncollectible is given back
   (documented for void; assumed for uncollectible).
8. The minimum charge is that of the plan's currency. An account that settles
   in another currency has that one's minimum, converted.
9. Refunds do not return the processor's fee; whether a won dispute returns the
   dispute fee is a provider setting (`SimConfig::return_dispute_fee_on_win`).

Deliberately different from Stripe:

- Stripe waits about an hour between creating a renewal invoice and charging
  it. The engine charges at the boundary instant.
- Stripe leaves an unpaid first invoice `incomplete` for 23 hours. The engine
  ends the sign-up at once.
- Stripe lets the merchant decide about access while collection is paused.
  Here a void period gives no access, and resuming in one restarts the cycle.
- Stripe keeps pending prorations on the customer after an immediate cancel;
  the engine drops them. For `Unpaid` subscriptions Stripe keeps drafting
  invoices; the engine records void ones.
- Smart Retries (Stripe's ML schedule) is not modelled, only fixed schedules.
- Only Stripe's classic proration mode is implemented (credit based on the
  current price), not `billing_mode=flexible`.

Not built: pruning of stored idempotency results (they are kept for good), tax, multiple subscriptions per member at once (one live
subscription per member), multiple items or quantities per subscription,
coupons on rentals, redemption limits and expiry on coupons, 3-D Secure
recovery flows, payout reconciliation webhooks, webhook signature
verification (the server's job).

## The Stripe provider

`--features stripe` compiles `stripe::StripeProvider<T: StripeTransport>`. It
is a **skeleton**: it builds requests (`PaymentIntent` off-session with an
idempotency key, `Refund`, `Payout`, customers, payment-method attach, test
clocks, and the equivalent Billing `Subscription` for parity runs) and parses
responses and webhook events, but it has no HTTP client and no key. The server
supplies the transport and reads the key from its environment. Its unit tests
only check request shapes against a canned transport. It has never been run
against Stripe.

## Checks

Set a private target directory first:

```sh
export CARGO_TARGET_DIR=/path/to/a/private/target
```

| Command | What it checks |
| --- | --- |
| `cargo test -p studio-billing` | Unit tests, 22 hand-checked Stripe cases, 12 engine-rule tests, 11 tests of what the server relies on (`tests/server_rules.rs`), 11 property tests, and `sim_small` (3 x 400 accounts against the oracle). Needs `python3` |
| `cargo test -p studio-billing --release -- --ignored sim_10k` | **The full check**: 10,000 accounts, 50 tenants, 24 months, against the oracle. Prints accounts, invoices, total charged, mismatches, runtime. `SIM_SEED=n` changes the seed |
| `cargo run -p studio-billing --release --bin sim_10k -- [--seed n] [--accounts n] [--tenants n] [--months n] [--out file]` | The same check as a binary; exits 1 on any mismatch |
| `python3 crates/studio-billing/oracle/oracle.py dump.json --show 17` | What the oracle expects for account 17, next to what the engine did |
| `python3 crates/studio-billing/oracle/mutation_check.py` | Plants 24 bugs in the engine one at a time, re-runs a 3,000-account simulation for each, and reports whether the oracle caught it (all 24 were caught when this was written). It edits and restores `src/*.rs`, so run it on a clean tree |
| `cargo test -p studio-billing --features stripe` | Adds the Stripe skeleton's request-shape tests |
| `cargo clippy -p studio-billing --all-targets` and `cargo fmt -p studio-billing --check` | Lints |

### What the simulation covers

`scenario::generate` is seeded and deterministic. Accounts sign up at random
instants biased toward the 29th, 30th, 31st, leap day, midnight and 23:59:59;
with and without trials and coupons; some are imported with an existing
renewal date (some with a 31st anchor and a clamped date), and some of those
are imported again with other terms, before, on and after the first charge.
Some plans and coupons leave less than the smallest charge. They switch plans
mid-cycle (same and different interval), cancel both ways, pause and resume,
change cards, retry invoices, rent and buy, get refunded in full and in part,
and get disputed. Cards decline in windows, expire (some on the exact second
of a renewal), and recover on a retry (some windows end on the exact second
of one). Some commands land on the exact second of a renewal. Plans and
products change price over time. Tenants differ in currency, platform fee,
rounding rule and dunning policy.

The driver replays a share of commands with the same idempotency key (at once
or weeks later), delivers webhooks late, duplicated and out of order, and pays
out each tenant monthly.

### The oracle

`oracle/oracle.py` shares no code with the engine. It walks one account at a
time through its own timeline, uses Python's `calendar` and `datetime` for
dates and exact `Fraction`s for rounding, and recomputes every invoice
(date, period, total, credit applied, amount due, status, paid date), every
charge (amount, both fees, refunds, dispute state), every subscription's final
state, every member's credit, every `can_watch` probe, and all twelve ledger
balances of every tenant. Payout amounts are taken from the run (they depend
on when webhooks arrive); the oracle checks that cash plus payouts is right.

Its limit: it was written by the same author from the same rules. It catches
arithmetic, date, state-machine and bookkeeping errors in the engine; it does
not catch a rule that is wrong in both. That is what the hand-checked cases
against Stripe's documentation are for, and why the list of assumptions above
matters.
