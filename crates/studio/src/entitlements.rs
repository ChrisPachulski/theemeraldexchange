//! Who may watch what. The real billing engine (`crates/studio-billing`) will
//! implement [`Entitlements`] next phase; [`SimpleEntitlements`] is the
//! in-crate rule set used until then.

use crate::db::{DbResult, TenantDb, User, Video};
use std::future::Future;
use std::pin::Pin;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Free title.
    AllowFree,
    /// The tenant's own owner or staff.
    AllowStaff,
    /// Active subscription whose renewal instant is still ahead.
    AllowSubscription,
    /// Rental that has not run out.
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

/// Free titles for everyone; staff see everything; members need an active
/// subscription (renewal instant in the future) or an unexpired rental.
pub struct SimpleEntitlements;

impl Entitlements for SimpleEntitlements {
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
            if tenant.has_active_subscription(&user.id, at).await? {
                return Ok(Decision::AllowSubscription);
            }
            if tenant.has_rental(&user.id, &video.id, at).await? {
                return Ok(Decision::AllowRental);
            }
            Ok(Decision::DenyNotEntitled)
        })
    }
}
