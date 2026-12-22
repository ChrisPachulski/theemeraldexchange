//! `EEX_FUZZ_TARGET=<name> cargo fuzz run any`: the named target under the
//! same time and memory bounds as the stable engine.
#![no_main]

use std::path::PathBuf;
use std::sync::OnceLock;

use emerald_fuzz::{guard, targets};
use libfuzzer_sys::fuzz_target;

#[global_allocator]
static ALLOC: guard::Counting = guard::Counting;

fuzz_target!(|data: &[u8]| {
    static TARGET: OnceLock<(&targets::Target, PathBuf)> = OnceLock::new();
    let (target, dir) = TARGET.get_or_init(|| {
        let name = std::env::var("EEX_FUZZ_TARGET").expect("EEX_FUZZ_TARGET names the target");
        let target = targets::find(&name).expect("an unknown EEX_FUZZ_TARGET");
        (target, emerald_fuzz::corpus::fuzz_dir().join("artifacts").join(name))
    });
    let out = guard::execute(target.name, target.run, data, &target.limits, dir);
    if let Some(f) = out.failure {
        // libFuzzer saves the input when the process aborts.
        eprintln!("FAIL {}: {f}", target.name);
        std::process::abort();
    }
});
