//! A tiny hand-driven world for tests: one USD tenant, the simulated provider.
#![allow(dead_code)]

use studio_billing::*;

pub fn ts(y: i64, m: u32, d: u32, h: u32, mi: u32, s: u32) -> Timestamp {
    Timestamp::from_ymd_hms(y, m, d, h, mi, s)
}

pub struct World {
    pub e: Engine,
    pub p: SimProvider,
    pub tenant: TenantId,
    keys: u32,
}

pub fn world_with(platform_fee: PlatformFee, dunning: DunningPolicy) -> World {
    let created = ts(2023, 12, 1, 0, 0, 0);
    let mut e = Engine::new(created);
    let tenant = e
        .create_tenant(
            TenantConfig {
                name: "studio".into(),
                currency: Currency::Usd,
                platform_fee,
                dunning,
            },
            created,
        )
        .unwrap();
    World {
        e,
        p: SimProvider::new(SimConfig::default()),
        tenant,
        keys: 0,
    }
}

/// No platform fee; retries at +3, +5, +7 days, then cancel.
pub fn world() -> World {
    world_with(
        PlatformFee {
            monthly_fixed: 0,
            percent_bps: 0,
            rounding: Rounding::HalfUp,
            refund_on_refund: true,
        },
        DunningPolicy::default(),
    )
}

impl World {
    pub fn key(&mut self) -> String {
        self.keys += 1;
        format!("k{}", self.keys)
    }

    pub fn plan(&mut self, interval: Interval, cents: i64, trial_days: u32) -> PlanId {
        self.e
            .create_plan(
                self.tenant,
                NewPlan {
                    name: "plan".into(),
                    interval,
                    amount: Money::usd(cents),
                    trial_days,
                    access: Access::All,
                },
                ts(2023, 12, 1, 0, 0, 0),
            )
            .unwrap()
    }

    pub fn coupon(&mut self, kind: CouponKind, duration: CouponDuration) -> CouponId {
        self.e
            .create_coupon(
                self.tenant,
                NewCoupon {
                    name: "coupon".into(),
                    kind,
                    duration,
                },
            )
            .unwrap()
    }

    pub fn member(&mut self, card: SimCard) -> MemberId {
        let m = self.e.create_member(&mut self.p, self.tenant, "m").unwrap();
        self.set_card(m, card);
        m
    }

    pub fn set_card(&mut self, m: MemberId, card: SimCard) {
        let token = self.key();
        self.p.register_card(&token, card);
        self.e
            .attach_payment_method(&mut self.p, m, &provider::PaymentMethodInput { token })
            .unwrap();
    }

    pub fn subscribe(&mut self, m: MemberId, plan: PlanId, at: Timestamp) -> SubscriptionId {
        let k = self.key();
        self.e
            .subscribe(&mut self.p, m, plan, SubscribeOptions::default(), at, &k)
            .unwrap()
    }

    pub fn subscribe_with(
        &mut self,
        m: MemberId,
        plan: PlanId,
        coupon: CouponId,
        at: Timestamp,
    ) -> SubscriptionId {
        let k = self.key();
        let opts = SubscribeOptions {
            trial_days: None,
            coupon: Some(coupon),
        };
        self.e
            .subscribe(&mut self.p, m, plan, opts, at, &k)
            .unwrap()
    }

    pub fn change_plan(&mut self, s: SubscriptionId, plan: PlanId, at: Timestamp) {
        let k = self.key();
        self.e.change_plan(&mut self.p, s, plan, at, &k).unwrap();
    }

    pub fn cancel(&mut self, s: SubscriptionId, mode: CancelMode, at: Timestamp) {
        let k = self.key();
        self.e.cancel(&mut self.p, s, mode, at, &k).unwrap();
    }

    pub fn advance(&mut self, to: Timestamp) {
        self.e.advance_to(&mut self.p, to);
    }

    /// Every invoice of the member: (created, total in cents).
    pub fn billed(&self, m: MemberId) -> Vec<(String, i64)> {
        self.invoices(m)
            .iter()
            .map(|i| (i.created_at.iso(), i.total))
            .collect()
    }

    pub fn invoices(&self, m: MemberId) -> Vec<&Invoice> {
        self.e.invoices().iter().filter(|i| i.member == m).collect()
    }

    /// Every successful charge of the member: (when, cents).
    pub fn charged(&self, m: MemberId) -> Vec<(String, i64)> {
        self.e
            .charges()
            .iter()
            .filter(|c| c.member == m)
            .map(|c| (c.at.iso(), c.amount))
            .collect()
    }

    pub fn balance(&self, a: Account) -> i64 {
        self.e.ledger(self.tenant).unwrap().balance(a)
    }
}

pub fn list(items: &[(&str, i64)]) -> Vec<(String, i64)> {
    items.iter().map(|(a, b)| (a.to_string(), *b)).collect()
}
