//! media-core's slice of the API contract (contract/parts/media-core.json):
//! the walked route table, one operation per route and in-process
//! conformance. Test-only.

use api_contract::{Op, Part, Reg, RouteEntry};

use super::testsupport::test_state;

pub(crate) async fn routes() -> Vec<RouteEntry> {
    api_contract::walk(&super::router(test_state().await))
}

fn operations(_reg: &mut Reg) -> Vec<Op> {
    Vec::new()
}

pub(crate) async fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("media-core", routes().await, ops, reg.finish())
}

#[tokio::test]
async fn contract_part_is_current() {
    api_contract::check_part(&part().await, &Default::default());
}
