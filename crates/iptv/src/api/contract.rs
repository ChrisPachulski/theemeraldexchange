//! The iptv service's slice of the API contract (contract/parts/iptv.json):
//! the walked route table (DVR mounted), one operation per route and
//! in-process conformance. Test-only.

use std::sync::Arc;

use api_contract::{Op, Part, Reg, RouteEntry};

use super::*;
use crate::catalog::tests::pool;
use crate::config::test_config;

pub(super) const PRINCIPAL_SECRET: &str = "pppppppppppppppppppppppppppppppppppppppp";

pub(super) async fn state() -> (AppState, SqlitePool, tempfile::TempDir) {
    let (pool, dir) = pool().await;
    let rec = dir.path().join("rec");
    let config = test_config(&[
        ("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce"),
        ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
        ("DVR_ENABLED", "1"),
        ("DVR_DIR", rec.to_str().unwrap()),
        ("IPTV_FFMPEG_BIN", "/nonexistent/eex-test/ffmpeg"),
        ("XTREAM_HOST", "https://prov.example"),
        ("XTREAM_USERNAME", "u"),
        ("XTREAM_PASSWORD", "p"),
    ]);
    (AppState::new(pool.clone(), Arc::new(config)), pool, dir)
}

pub(crate) async fn routes() -> Vec<RouteEntry> {
    let (state, _pool, _dir) = state().await;
    api_contract::walk(&router(state))
}

fn operations(_reg: &mut Reg) -> Vec<Op> {
    Vec::new()
}

pub(crate) async fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("iptv", routes().await, ops, reg.finish())
}

#[tokio::test]
async fn contract_part_is_current() {
    api_contract::check_part(&part().await, &Default::default());
}
