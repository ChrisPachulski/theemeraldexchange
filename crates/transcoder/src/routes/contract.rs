//! The transcoder's slice of the API contract
//! (contract/parts/transcoder.json): the walked route table and one
//! operation per route. Test-only.

use api_contract::{Op, Part, Reg, RouteEntry};

use super::*;
use crate::args::HwEncoder;
use crate::concurrency::{Caps, Limiter};

pub(super) fn state(tmp: &tempfile::TempDir) -> AppState {
    AppState {
        sessions: SessionManager::new(
            Limiter::new(Caps::default()),
            "/nonexistent/eex-test/ffmpeg".into(),
            tmp.path().join("sessions"),
            HwEncoder::VideoToolbox,
        ),
        principal_mode: PrincipalMode::Off,
        internal_principal_secret: None,
        langid: LangId::default(),
    }
}

pub(crate) fn routes() -> Vec<RouteEntry> {
    let tmp = tempfile::tempdir().unwrap();
    api_contract::walk(&router(state(&tmp)))
}

fn operations(_reg: &mut Reg) -> Vec<Op> {
    Vec::new()
}

pub(crate) fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("transcoder", routes(), ops, reg.finish())
}

#[test]
fn contract_part_is_current() {
    api_contract::check_part(&part(), &Default::default());
}
