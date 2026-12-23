//! The recommender's slice of the API contract
//! (contract/parts/recommender.json): the walked route table and one
//! operation per route. Internal only: the gateway is its sole caller and no
//! client reaches it. Test-only.

use api_contract::part::auth::{INTERNAL_OPEN, SHARED_SECRET};
use api_contract::schema::source::DECLARED;
use api_contract::{Op, Part, Reg, RouteEntry, any, constant, int, obj, op};
use serde_json::{Value, json};

use super::*;

pub(crate) async fn routes() -> Vec<RouteEntry> {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("exchange.db").display().to_string();
    let pairs = [("RECOMMENDER_DB_PATH".to_string(), db)];
    let config =
        Config::from_lookup(move |k| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
            .unwrap();
    let pool = crate::db::open(&config.db_path).await.unwrap();
    api_contract::walk(&router(AppState {
        pool,
        config: Arc::new(config),
        caches: Default::default(),
    }))
}

/// FastAPI-style errors: `{"detail": ...}`.
fn detail() -> Value {
    obj(&[("detail", any())])
}

fn event(path: &str, summary: &str, ok: Value) -> Op {
    op("POST", path)
        .tag("recommender")
        .sum(summary)
        .auth(SHARED_SECRET)
        .gate("internal-principal")
        .body_untyped(
            "application/json",
            "validated field by field (422 lists the violations)",
        )
        .json(200, ok, DECLARED)
        .json(401, detail(), DECLARED)
        .json(403, detail(), DECLARED)
        .json(422, detail(), DECLARED)
        .json(503, detail(), DECLARED)
        .binary(500, "text/plain", "Internal Server Error")
}

fn operations(_reg: &mut Reg) -> Vec<Op> {
    let ok = obj(&[("ok", constant(json!(true)))]);
    let count = obj(&[("count", int())]);
    let mut ops = vec![
        op("GET", "/health")
            .tag("recommender")
            .sum("Liveness, model and catalog state (private listener)")
            .auth(INTERNAL_OPEN)
            .unspecified(200, "status document")
            .unspecified(503, "status document"),
        op("GET", "/metrics/funnel")
            .tag("recommender")
            .sum("Impression-to-conversion funnel (GET /api/recommender/metrics relays it)")
            .auth(SHARED_SECRET)
            .q("window_days?", int())
            .unspecified(200, "funnel metrics")
            .json(401, detail(), DECLARED)
            .json(403, detail(), DECLARED)
            .json(422, detail(), DECLARED)
            .json(503, detail(), DECLARED),
        event("/score", "Score candidates for a member", obj(&[]))
            .unspecified(200, "ranked items with timings"),
        event(
            "/events/feedback",
            "Record a like/dislike/watched/clicked signal",
            ok.clone(),
        ),
        event(
            "/events/feedback/clear",
            "Clear a member's signal on a title",
            ok.clone(),
        ),
        event(
            "/events/shown",
            "Record titles shown to a member",
            count.clone(),
        ),
        event("/events/impressions", "Record ranked impressions", count),
        event("/events/rejection", "Record a household veto", ok.clone()),
        event("/events/rejection/clear", "Clear a household veto", ok),
    ];
    // `method_not_allowed_fallback` puts a 405 handler on every route.
    let paths: Vec<String> = ops.iter().map(|o| o.path.clone()).collect();
    for path in paths {
        ops.push(
            op("ANY", &path)
                .tag("recommender")
                .sum("Any other method: FastAPI-style 405")
                .auth(INTERNAL_OPEN)
                .json(405, detail(), DECLARED),
        );
    }
    ops
}

pub(crate) async fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("recommender", routes().await, ops, reg.finish())
}

#[tokio::test]
async fn contract_part_is_current() {
    api_contract::check_part(&part().await, &Default::default());
}
