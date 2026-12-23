//! The `ImportPlan`: what Emerald Studio should end up holding for a tenant.
//!
//! Every instant is an RFC 3339 UTC string (`2025-03-04T15:30:00Z`). Every
//! `id` is deterministic (see [`crate::ids`]). An entity whose `needs_human`
//! list is not empty must not be applied without a person looking at it; the
//! fields that are uncertain are `null`, never filled with a guess.

use serde::{Deserialize, Serialize};

/// Version of the plan schema. Bumped on any incompatible change.
pub const PLAN_SCHEMA_VERSION: u32 = 1;

/// Everything to import for one tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ImportPlan {
    /// Schema version, [`PLAN_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Tenant the plan is scoped to. Part of every id.
    pub tenant: String,
    /// Where the data came from: always `vimeo_ott`.
    pub source: String,
    /// `false` when the export is known to be incomplete (missing pages,
    /// unreadable files). The report says what is missing.
    pub complete: bool,
    /// Videos, ordered by source id.
    pub videos: Vec<PlanVideo>,
    /// Collections (series, seasons, playlists, categories, movies).
    pub collections: Vec<PlanCollection>,
    /// Products as sold by the seller.
    pub products: Vec<PlanProduct>,
    /// Priced plans: one per product and billing interval.
    pub plans: Vec<PlanPlan>,
    /// Members, ordered by email.
    pub members: Vec<PlanMember>,
    /// Subscriptions.
    pub subscriptions: Vec<PlanSubscription>,
    /// One-off purchases and rentals.
    pub purchases: Vec<PlanPurchase>,
}

/// A video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanVideo {
    /// Stable id.
    pub id: String,
    /// Vimeo OTT video id.
    pub source_id: String,
    /// Title; `null` if the export had none (then `needs_human` says so).
    pub title: Option<String>,
    /// Description.
    pub description: Option<String>,
    /// Length in whole seconds.
    pub duration_seconds: Option<u64>,
    /// Best downloadable rendition listed in the export.
    pub source_file: Option<SourceFile>,
    /// API address that lists the video's files, when given.
    pub files_api_url: Option<String>,
    /// Largest thumbnail address.
    pub thumbnail_url: Option<String>,
    /// Series name from the video's metadata.
    pub series_name: Option<String>,
    /// Season number from the video's metadata.
    pub season_number: Option<i64>,
    /// Episode number from the video's metadata.
    pub episode_number: Option<i64>,
    /// Tags.
    pub tags: Vec<String>,
    /// `free` or `paid`.
    pub access: String,
    /// `export` if the export said free/paid, `defaulted` if it was silent
    /// and the video was made paid (the safe side).
    pub access_basis: String,
    /// `published`, `scheduled`, `unpublished` or `processing`.
    pub publish_state: String,
    /// When a scheduled video goes live.
    pub scheduled_at: Option<String>,
    /// Creation time at the source.
    pub source_created_at: Option<String>,
    /// Reasons a person must look at this video. Empty means clean.
    pub needs_human: Vec<String>,
}

/// A downloadable file of a video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SourceFile {
    /// Address of the file.
    pub url: String,
    /// Quality label (`1080p`, `source`, `adaptive`).
    pub quality: Option<String>,
    /// Container or format (`mp4`, `m3u8`).
    pub format: Option<String>,
    /// Size in bytes.
    pub size_bytes: Option<u64>,
}

/// A collection and its ordered contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanCollection {
    /// Stable id.
    pub id: String,
    /// Vimeo OTT collection id.
    pub source_id: String,
    /// Name.
    pub name: Option<String>,
    /// `series`, `season`, `movie`, `playlist`, `category` or `unknown`.
    pub kind: String,
    /// Description.
    pub description: Option<String>,
    /// Season number, for seasons.
    pub season_number: Option<i64>,
    /// Contents in display order.
    pub items: Vec<CollectionItem>,
    /// Reasons a person must look at this collection.
    pub needs_human: Vec<String>,
}

/// One entry of a collection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CollectionItem {
    /// 1-based position.
    pub position: u32,
    /// `video` or `collection`.
    pub kind: String,
    /// Stable id of the video or collection.
    pub id: String,
    /// Its Vimeo OTT id.
    pub source_id: String,
    /// `false` when the item is not in the export (see the report).
    pub present: bool,
}

/// A product.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanProduct {
    /// Stable id.
    pub id: String,
    /// Vimeo OTT product id (or `name:<name>` when only a name is known).
    pub source_id: String,
    /// Name.
    pub name: Option<String>,
    /// Description.
    pub description: Option<String>,
    /// Whether it is on sale.
    pub active: Option<bool>,
    /// Reasons a person must look at this product.
    pub needs_human: Vec<String>,
}

/// A priced plan of a product.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanPlan {
    /// Stable id.
    pub id: String,
    /// Stable id of the product.
    pub product_id: String,
    /// `month`, `year`, `purchase` or `rental`.
    pub interval: String,
    /// Price in the currency's minor unit (cents).
    pub price_cents: Option<i64>,
    /// ISO 4217 currency code.
    pub currency: Option<String>,
    /// Free trial length in days, when the export states one.
    pub trial_days: Option<u32>,
    /// Reasons a person must look at this plan.
    pub needs_human: Vec<String>,
}

/// A member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanMember {
    /// Stable id.
    pub id: String,
    /// What the id was derived from: `customer_id` or `email`.
    pub id_basis: String,
    /// Vimeo OTT customer ids of this person.
    pub source_customer_ids: Vec<String>,
    /// Normalised email (see the README for the rule).
    pub email: String,
    /// First name.
    pub first_name: Option<String>,
    /// Last name.
    pub last_name: Option<String>,
    /// Name in one piece: the export's `name` column when it has one,
    /// otherwise first and last name joined by a space.
    pub full_name: Option<String>,
    /// When the account was created, if the export gives an exact instant.
    pub created_at: Option<String>,
    /// Creation date when only the calendar date is certain.
    pub created_on: Option<String>,
    /// Consent to marketing email. Unknown is stored as `false`.
    pub marketing_opt_in: bool,
    /// `subscribed`, `canceled`, `lapsed`, `buyer`, `registered` or `unknown`.
    pub status: String,
    /// Reasons a person must look at this member.
    pub needs_human: Vec<String>,
}

/// A subscription of a member to a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanSubscription {
    /// Stable id.
    pub id: String,
    /// Stable id of the member.
    pub member_id: String,
    /// Email of the member (convenience for review).
    pub member_email: String,
    /// Stable id of the plan, when product and interval are known.
    pub plan_id: Option<String>,
    /// Stable id of the product.
    pub product_id: Option<String>,
    /// Vimeo OTT product id.
    pub source_product_id: Option<String>,
    /// `active`, `trialing`, `canceled`, `expired`, `paused`, `comped`,
    /// `refunded`, `past_due` or `unknown`.
    pub status: String,
    /// `month`, `year`, or `none` for comped access.
    pub interval: Option<String>,
    /// When the member is next charged. Only set for `active` and `trialing`
    /// subscriptions whose date is exact; otherwise `null`.
    pub next_renewal_at: Option<String>,
    /// End of the period already granted: access lasts until then. For a
    /// canceled subscription this is when access stops, with no renewal.
    pub access_until: Option<String>,
    /// Calendar date read from the export when no exact instant could be
    /// established. Information for the reviewer only.
    pub date_hint: Option<String>,
    /// `stripe`, `apple`, `google`, `roku`, `amazon` or `unknown`.
    pub billing_platform: String,
    /// The platform value as exported.
    pub source_platform: Option<String>,
    /// Whether billing can continue without the member acting (Stripe only,
    /// and only with a provider customer id).
    pub billing_movable: bool,
    /// Customer id at the payment provider, such as Stripe `cus_...`.
    pub provider_customer_id: Option<String>,
    /// Coupon or promotion code in force.
    pub coupon: Option<String>,
    /// Reasons a person must look at this subscription.
    pub needs_human: Vec<String>,
}

/// A one-off purchase or a rental.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanPurchase {
    /// Stable id.
    pub id: String,
    /// Stable id of the member.
    pub member_id: String,
    /// Email of the member.
    pub member_email: String,
    /// Stable id of the product.
    pub product_id: Option<String>,
    /// Vimeo OTT product id.
    pub source_product_id: Option<String>,
    /// `purchase` or `rental`.
    pub kind: String,
    /// When access ends. `null` for purchases (they do not expire).
    pub expires_at: Option<String>,
    /// Calendar date when no exact instant could be established.
    pub date_hint: Option<String>,
    /// Coupon used.
    pub coupon: Option<String>,
    /// Reasons a person must look at this purchase.
    pub needs_human: Vec<String>,
}
