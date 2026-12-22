//! The gateway's slice of the API contract (contract/parts/gateway.json):
//! the walked route table of the real edge router, one operation per route
//! and in-process conformance. Test-only.

use std::collections::BTreeSet;

use api_contract::{Op, Part, Reg, RouteEntry};

use crate::testutil;

/// Everything on: media-core, IPTV, DVR.
const FULL: &[(&str, &str)] = &[("USE_MEDIA_CORE", "1"), ("DVR_ENABLED", "1")];
/// No media-core (the TMDB artwork redirect appears), no IPTV, no DVR.
const BARE: &[(&str, &str)] = &[("IPTV_DISABLED", "1")];

async fn walk_with(extra: &[(&str, &str)]) -> Vec<RouteEntry> {
    let dir = tempfile::tempdir().unwrap();
    let st = testutil::user_state(&dir, extra).await;
    api_contract::walk(&crate::app::api_routes(&st))
}

/// The union of the route tables of both configurations.
pub(crate) async fn routes() -> Vec<RouteEntry> {
    let mut all: BTreeSet<RouteEntry> = walk_with(FULL).await.into_iter().collect();
    all.extend(walk_with(BARE).await);
    all.into_iter().collect()
}

/// The routes the merged auth router contributes (contract/parts/auth.json
/// documents them).
async fn auth_keys() -> BTreeSet<(String, String)> {
    let dir = tempfile::tempdir().unwrap();
    let st = testutil::user_state(&dir, &[]).await;
    api_contract::walk::pairs(&api_contract::walk(&auth::router(st.auth.clone())))
        .into_iter()
        .collect()
}

fn operations(_reg: &mut Reg) -> Vec<Op> {
    Vec::new()
}

pub(crate) async fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("gateway", routes().await, ops, reg.finish())
}

#[tokio::test]
async fn contract_part_is_current() {
    api_contract::check_part(&part().await, &auth_keys().await);
}
