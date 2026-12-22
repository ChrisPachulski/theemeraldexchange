//! Typed identifiers. All are dense indices assigned by the engine.

use serde::{Deserialize, Serialize};

macro_rules! id {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(
            Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub u64);
        impl $name {
            pub(crate) fn idx(self) -> usize {
                self.0 as usize
            }
        }
    };
}

id!(/// A business renting the service.
    TenantId);
id!(/// A subscription plan of one tenant.
    PlanId);
id!(/// A rental or one-off purchase product of one tenant.
    ProductId);
id!(/// A coupon of one tenant.
    CouponId);
id!(/// A member (end customer) of one tenant.
    MemberId);
id!(/// A subscription of one member.
    SubscriptionId);
id!(/// An invoice.
    InvoiceId);
id!(/// A successful charge.
    ChargeId);
id!(/// A rental or purchase.
    PurchaseId);

/// A video, in the tenant's own numbering.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VideoId(pub u64);
