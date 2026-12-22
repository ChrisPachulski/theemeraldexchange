//! The recommender's slice of the API contract
//! (contract/parts/recommender.json): the walked route table and one
//! operation per route. Internal only: the gateway is its sole caller.
//! Test-only.

use api_contract::{Op, Part, Reg, RouteEntry};

use super::*;

pub(crate) async fn routes() -> Vec<RouteEntry> {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("exchange.db").display().to_string();
    let pairs = [("RECOMMENDER_DB_PATH".to_string(), db)];
    let config = Config::from_lookup(move |k| {
        pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    })
    .unwrap();
    let pool = crate::db::open(&config.db_path).await.unwrap();
    api_contract::walk(&router(AppState {
        pool,
        config: Arc::new(config),
        caches: Default::default(),
    }))
}

fn operations(_reg: &mut Reg) -> Vec<Op> {
    Vec::new()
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
