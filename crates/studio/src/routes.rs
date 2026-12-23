//! THE route table. Every route the server answers is added through
//! [`RouteSet::add`], which registers it with axum AND records it in the
//! inventory in the same call. The inventory is therefore the router: the
//! attacker sweep iterates it, so a route cannot be added without being swept.
//! (`routes::tests` fails if a route is registered anywhere else in the crate.)

use crate::api;
use crate::billing_api as bill;
use crate::move_api as mv;
use crate::state::AppState;
use crate::web;
use axum::Router;
use axum::handler::Handler;
use axum::http::Method;
use axum::routing::{MethodFilter, on};

/// Who a route is meant for. The extractor in the handler enforces it; the
/// sweep checks that the enforcement matches this label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Area {
    /// Health and version: any host, no data.
    System,
    /// Embedded pages and static assets.
    Page,
    /// Anyone on a tenant's host (subject to that tenant's catalogue setting).
    Public,
    /// A signed-in account of the tenant.
    Member,
    /// The tenant's owner or staff.
    Staff,
    /// The tenant's owner only.
    Owner,
    /// The platform operator, on the platform host.
    Platform,
    /// Signed-URL media.
    Media,
}

#[derive(Clone, Debug)]
pub struct RouteInfo {
    pub method: Method,
    pub path: &'static str,
    pub area: Area,
}

pub struct RouteSet {
    router: Router<AppState>,
    inventory: Vec<RouteInfo>,
}

impl RouteSet {
    fn add<H, T>(&mut self, method: Method, path: &'static str, area: Area, handler: H)
    where
        H: Handler<T, AppState>,
        T: 'static,
    {
        let filter = MethodFilter::try_from(method.clone()).expect("routable method");
        let router = std::mem::take(&mut self.router);
        self.router = router.route(path, on(filter, handler));
        self.inventory.push(RouteInfo { method, path, area });
    }
}

fn table() -> RouteSet {
    use Area::*;
    let (get, post, put, patch, delete) = (
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
    );
    let mut r = RouteSet {
        router: Router::new(),
        inventory: Vec::new(),
    };

    r.add(get.clone(), "/healthz", System, api::healthz);
    r.add(get.clone(), "/version", System, api::version);

    r.add(get.clone(), "/", Page, web::index);
    r.add(get.clone(), "/admin", Page, web::admin_page);
    r.add(get.clone(), "/assets/{file}", Page, web::asset);
    r.add(get.clone(), "/theme.css", Public, api::theme_css);
    r.add(get.clone(), "/logo", Public, api::logo);

    r.add(get.clone(), "/api/branding", Public, api::get_branding);
    r.add(get.clone(), "/api/session", Public, api::session);
    r.add(post.clone(), "/api/auth/signup", Public, api::signup);
    r.add(post.clone(), "/api/auth/login", Public, api::login);
    r.add(post.clone(), "/api/auth/claim", Public, api::claim);
    r.add(post.clone(), "/api/auth/logout", Member, api::logout);
    r.add(get.clone(), "/api/catalogue", Public, api::catalogue);
    r.add(get.clone(), "/api/videos/{id}", Public, api::get_video);
    r.add(post.clone(), "/api/videos/{id}/play", Public, api::play);
    r.add(
        post.clone(),
        "/api/videos/{id}/progress",
        Member,
        api::progress,
    );
    r.add(get.clone(), "/api/account", Member, api::account);
    r.add(
        post.clone(),
        "/api/account/password",
        Member,
        api::change_password,
    );

    r.add(get.clone(), "/api/billing", Member, bill::get_billing);
    r.add(
        get.clone(),
        "/api/billing/invoices",
        Member,
        bill::get_invoices,
    );
    r.add(
        put.clone(),
        "/api/billing/payment-method",
        Member,
        bill::set_payment_method,
    );
    r.add(
        post.clone(),
        "/api/billing/subscription",
        Member,
        bill::subscribe,
    );
    r.add(
        patch.clone(),
        "/api/billing/subscription",
        Member,
        bill::change_plan,
    );
    r.add(
        post.clone(),
        "/api/billing/subscription/cancel",
        Member,
        bill::cancel,
    );
    r.add(post.clone(), "/api/billing/pay", Member, bill::pay);
    r.add(post.clone(), "/api/videos/{id}/buy", Member, bill::buy);

    r.add(get.clone(), "/media/thumb/{id}", Public, api::thumb);
    r.add(
        get.clone(),
        "/media/hls/{token}/{*path}",
        Media,
        api::media_hls,
    );

    r.add(
        get.clone(),
        "/api/admin/videos",
        Staff,
        api::admin_list_videos,
    );
    r.add(
        post.clone(),
        "/api/admin/videos",
        Staff,
        api::admin_create_video,
    );
    r.add(
        get.clone(),
        "/api/admin/videos/{id}",
        Staff,
        api::admin_get_video,
    );
    r.add(
        patch.clone(),
        "/api/admin/videos/{id}",
        Staff,
        api::admin_update_video,
    );
    r.add(
        delete.clone(),
        "/api/admin/videos/{id}",
        Staff,
        api::admin_delete_video,
    );
    r.add(
        put.clone(),
        "/api/admin/videos/{id}/source",
        Staff,
        api::admin_upload_source,
    );
    r.add(
        put.clone(),
        "/api/admin/videos/{id}/thumbnail",
        Staff,
        api::admin_upload_thumb,
    );
    r.add(get.clone(), "/api/admin/jobs", Staff, api::admin_jobs);
    r.add(
        get.clone(),
        "/api/admin/collections",
        Staff,
        api::admin_list_collections,
    );
    r.add(
        post.clone(),
        "/api/admin/collections",
        Staff,
        api::admin_create_collection,
    );
    r.add(
        patch.clone(),
        "/api/admin/collections/{id}",
        Staff,
        api::admin_update_collection,
    );
    r.add(
        delete.clone(),
        "/api/admin/collections/{id}",
        Staff,
        api::admin_delete_collection,
    );
    r.add(
        put.clone(),
        "/api/admin/collections/{id}/items",
        Staff,
        api::admin_set_collection_items,
    );
    r.add(
        get.clone(),
        "/api/admin/members",
        Staff,
        api::admin_list_members,
    );
    r.add(
        post.clone(),
        "/api/admin/members",
        Staff,
        api::admin_create_member,
    );
    r.add(
        patch.clone(),
        "/api/admin/members/{id}",
        Staff,
        api::admin_update_member,
    );
    r.add(
        post.clone(),
        "/api/admin/members/{id}/claim-link",
        Staff,
        api::admin_member_claim_link,
    );
    r.add(
        put.clone(),
        "/api/admin/members/{id}/subscription",
        Staff,
        api::admin_set_subscription,
    );
    r.add(
        put.clone(),
        "/api/admin/members/{id}/rentals/{video_id}",
        Staff,
        api::admin_grant_rental,
    );
    r.add(
        get.clone(),
        "/api/admin/plans",
        Staff,
        api::admin_list_plans,
    );
    r.add(
        post.clone(),
        "/api/admin/plans",
        Staff,
        api::admin_create_plan,
    );
    r.add(
        patch.clone(),
        "/api/admin/plans/{id}",
        Staff,
        api::admin_update_plan,
    );
    r.add(
        get.clone(),
        "/api/admin/branding",
        Staff,
        api::admin_get_branding,
    );
    r.add(
        put.clone(),
        "/api/admin/branding",
        Owner,
        api::admin_update_branding,
    );
    r.add(
        put.clone(),
        "/api/admin/branding/logo",
        Owner,
        api::admin_upload_logo,
    );
    r.add(
        get.clone(),
        "/api/admin/billing",
        Staff,
        bill::admin_billing,
    );
    r.add(
        get.clone(),
        "/api/admin/billing/payouts",
        Staff,
        bill::admin_payouts,
    );
    r.add(
        post.clone(),
        "/api/admin/billing/payouts",
        Owner,
        bill::admin_payout,
    );
    r.add(
        post.clone(),
        "/api/admin/billing/clock",
        Owner,
        bill::admin_move_clock,
    );
    r.add(
        get.clone(),
        "/api/admin/members/{id}/billing",
        Staff,
        bill::admin_member_billing,
    );
    r.add(
        post.clone(),
        "/api/admin/members/{id}/billing/refund",
        Staff,
        bill::admin_refund,
    );
    r.add(
        post.clone(),
        "/api/admin/members/{id}/billing/cancel",
        Staff,
        bill::admin_cancel,
    );
    r.add(get.clone(), "/api/admin/offers", Staff, bill::admin_offers);
    r.add(
        put.clone(),
        "/api/admin/videos/{id}/pricing",
        Staff,
        bill::admin_set_pricing,
    );
    r.add(get.clone(), "/api/admin/usage", Staff, api::admin_usage);
    r.add(post.clone(), "/api/admin/import", Owner, api::admin_import);

    // Moving a customer over: the same handlers for both.
    r.add(get.clone(), "/api/admin/move", Owner, mv::get);
    r.add(post.clone(), "/api/admin/move", Owner, mv::start);
    r.add(
        put.clone(),
        "/api/admin/move/{item}/files",
        Owner,
        mv::upload,
    );
    r.add(
        post.clone(),
        "/api/admin/move/{item}/preview",
        Owner,
        mv::preview,
    );
    r.add(
        post.clone(),
        "/api/admin/move/{item}/apply",
        Owner,
        mv::apply,
    );
    r.add(
        get.clone(),
        "/api/admin/move/{item}/report",
        Owner,
        mv::report,
    );
    r.add(delete.clone(), "/api/admin/move/{item}", Owner, mv::discard);
    r.add(get.clone(), "/api/admin/held", Owner, mv::held);
    r.add(
        post.clone(),
        "/api/admin/held/{kind}/{item}",
        Owner,
        mv::resolve,
    );
    r.add(put.clone(), "/api/admin/move-decisions", Owner, mv::decide);
    r.add(
        get.clone(),
        "/api/platform/tenants/{id}/move",
        Platform,
        mv::get,
    );
    r.add(
        post.clone(),
        "/api/platform/tenants/{id}/move",
        Platform,
        mv::start,
    );
    r.add(
        put.clone(),
        "/api/platform/tenants/{id}/move/{item}/files",
        Platform,
        mv::upload,
    );
    r.add(
        post.clone(),
        "/api/platform/tenants/{id}/move/{item}/preview",
        Platform,
        mv::preview,
    );
    r.add(
        post.clone(),
        "/api/platform/tenants/{id}/move/{item}/apply",
        Platform,
        mv::apply,
    );
    r.add(
        get.clone(),
        "/api/platform/tenants/{id}/move/{item}/report",
        Platform,
        mv::report,
    );
    r.add(
        delete.clone(),
        "/api/platform/tenants/{id}/move/{item}",
        Platform,
        mv::discard,
    );
    r.add(
        get.clone(),
        "/api/platform/tenants/{id}/held",
        Platform,
        mv::held,
    );
    r.add(
        post.clone(),
        "/api/platform/tenants/{id}/held/{kind}/{item}",
        Platform,
        mv::resolve,
    );
    r.add(
        put.clone(),
        "/api/platform/tenants/{id}/move-decisions",
        Platform,
        mv::decide,
    );

    r.add(
        get,
        "/api/platform/tenants",
        Platform,
        api::platform_list_tenants,
    );
    r.add(
        post.clone(),
        "/api/platform/tenants",
        Platform,
        api::platform_create_tenant,
    );
    r.add(
        patch,
        "/api/platform/tenants/{id}",
        Platform,
        api::platform_update_tenant,
    );
    r.add(
        post,
        "/api/platform/tenants/{id}/import",
        Platform,
        api::platform_import,
    );
    let _ = (put, delete);
    r
}

/// Every route, generated from the same table the router is built from.
pub fn inventory() -> Vec<RouteInfo> {
    table().inventory
}

/// The whole application: the route table wrapped in the tenant guard.
pub fn app(state: AppState) -> Router {
    table()
        .router
        .fallback(|| async { crate::error::ApiError::NotFound })
        .method_not_allowed_fallback(|| async { crate::error::ApiError::NotFound })
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::tenancy::guard,
        ))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Routes may only be registered through `RouteSet::add`.
    #[test]
    fn no_route_is_registered_outside_the_table() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src.clone()];
        let mut hits = Vec::new();
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().and_then(|x| x.to_str()) == Some("rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    let needles = [
                        concat!(".rou", "te("),
                        concat!(".ne", "st("),
                        concat!(".mer", "ge("),
                        concat!("route_", "service("),
                    ];
                    let n: usize = needles.iter().map(|k| text.matches(k).count()).sum();
                    if n > 0 {
                        hits.push((
                            p.strip_prefix(&src).unwrap().to_string_lossy().to_string(),
                            n,
                        ));
                    }
                }
            }
        }
        assert_eq!(
            hits,
            vec![("routes.rs".to_string(), 1)],
            "routes registered outside RouteSet::add"
        );
    }

    #[test]
    fn inventory_has_no_duplicates() {
        let inv = inventory();
        let mut seen = std::collections::HashSet::new();
        for r in &inv {
            assert!(
                seen.insert((r.method.clone(), r.path)),
                "duplicate {} {}",
                r.method,
                r.path
            );
        }
        assert!(inv.len() >= 50);
    }
}
