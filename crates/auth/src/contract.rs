//! The auth router's slice of the API contract (contract/parts/auth.json):
//! the walked route table, one operation per route and in-process
//! conformance. Test-only.

use api_contract::{Op, Part, Reg, RouteEntry};

pub(crate) async fn routes() -> Vec<RouteEntry> {
    let (_db, state) = crate::testutil::state().await;
    api_contract::walk(&crate::router(state))
}

fn operations(_reg: &mut Reg) -> Vec<Op> {
    Vec::new()
}

pub(crate) async fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("auth", routes().await, ops, reg.finish())
}

#[tokio::test]
async fn contract_part_is_current() {
    api_contract::check_part(&part().await, &Default::default());
}
