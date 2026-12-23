//! `EEX_FUZZ_TARGET=<name> cargo fuzz run any`: the named target under the
//! same time and memory bounds as the stable engine.
#![no_main]

use std::path::PathBuf;
use std::sync::OnceLock;

use emerald_fuzz::engine::{Rng, mutate};
use emerald_fuzz::{guard, runner, targets};
use libfuzzer_sys::{fuzz_mutator, fuzz_target, fuzzer_mutate};

#[global_allocator]
static ALLOC: guard::Counting = guard::Counting;

fn target() -> &'static (&'static targets::Target, PathBuf) {
    static TARGET: OnceLock<(&targets::Target, PathBuf)> = OnceLock::new();
    TARGET.get_or_init(|| {
        let name = std::env::var("EEX_FUZZ_TARGET").expect("EEX_FUZZ_TARGET names the target");
        let target = targets::find(&name).expect("an unknown EEX_FUZZ_TARGET");
        (
            target,
            emerald_fuzz::corpus::fuzz_dir()
                .join("artifacts")
                .join(name),
        )
    })
}

// libFuzzer's own mutations, with now and then a fresh input from the target's
// grammar, or a stack of structure-blind ones.
fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    let mut rng = Rng::new(u64::from(seed));
    let new = match rng.below(20) {
        0 => runner::generate(target().0, &mut rng),
        1 | 2 => mutate(&data[..size], &mut rng, &[], &[], max_size),
        _ => return fuzzer_mutate(data, size, max_size),
    };
    let n = new.len().min(max_size);
    data[..n].copy_from_slice(&new[..n]);
    n
});

fuzz_target!(|data: &[u8]| {
    let (target, dir) = target();
    let out = guard::execute(target.name, target.run, data, &target.limits, dir);
    if let Some(f) = out.failure {
        // libFuzzer saves the input when the process aborts.
        eprintln!("FAIL {}: {f}", target.name);
        std::process::abort();
    }
});
