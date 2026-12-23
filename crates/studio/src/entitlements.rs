//! Who may watch what: free titles, the tenant's own staff, access given by
//! staff, and, for billed members, whatever the billing engine
//! (`crates/studio-billing`) says.

use crate::db::{DbResult, TenantDb, User, Video};
use std::future::Future;
use std::pin::Pin;
use studio_billing::AccessBasis;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Free title.
    AllowFree,
    /// The tenant's own owner or staff.
    AllowStaff,
    /// A subscription period that is paid for, or given by staff.
    AllowSubscription,
    /// A rental that has not run out, or a purchase.
    AllowRental,
    /// Paid title and nobody is signed in.
    DenySignIn,
    /// Signed in, but nothing they hold covers this title.
    DenyNotEntitled,
}

impl Decision {
    pub fn allowed(self) -> bool {
        matches!(
            self,
            Decision::AllowFree
                | Decision::AllowStaff
                | Decision::AllowSubscription
                | Decision::AllowRental
        )
    }
}

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Entitlements: Send + Sync + 'static {
    /// May `member` (None = not signed in) watch `video` of `tenant` at `at`
    /// (unix seconds)? The tenant handle is the only way to read data, so an
    /// implementation cannot consult another tenant's records.
    fn can_watch<'a>(
        &'a self,
        tenant: &'a TenantDb,
        member: Option<&'a User>,
        video: &'a Video,
        at: i64,
    ) -> BoxFut<'a, DbResult<Decision>>;
}

/// Free titles for everyone; staff see everything; members need access given
/// by staff that has not run out, or a subscription, rental or purchase that
/// the billing engine says is paid for at this instant.
pub struct BilledEntitlements;

impl Entitlements for BilledEntitlements {
    fn can_watch<'a>(
        &'a self,
        tenant: &'a TenantDb,
        member: Option<&'a User>,
        video: &'a Video,
        at: i64,
    ) -> BoxFut<'a, DbResult<Decision>> {
        Box::pin(async move {
            if video.is_free() {
                return Ok(Decision::AllowFree);
            }
            let Some(user) = member else {
                return Ok(Decision::DenySignIn);
            };
            if user.role.is_staff() {
                return Ok(Decision::AllowStaff);
            }
            if tenant.has_granted_subscription(&user.id, at).await? {
                return Ok(Decision::AllowSubscription);
            }
            if tenant.has_rental(&user.id, &video.id, at).await? {
                return Ok(Decision::AllowRental);
            }
            // The tenant's billing clock: real time, unless a demo moved it.
            let ahead = tenant.billing_clock().clock() - crate::ids::now()
                + tenant.billing_clock_offset().await?;
            let at = studio_billing::Timestamp(at + ahead);
            Ok(
                match crate::billing::may_watch(tenant, &user.id, &video.id, at).await? {
                    Some(AccessBasis::Subscription) => Decision::AllowSubscription,
                    Some(AccessBasis::Purchase) => Decision::AllowRental,
                    None => Decision::DenyNotEntitled,
                },
            )
        })
    }
}
