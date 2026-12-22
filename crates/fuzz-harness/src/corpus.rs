//! Where inputs live: `fuzz/corpus/<target>/` (seeds, also libFuzzer's corpus),
//! `fuzz/regressions/<target>/` (inputs that once failed; replayed by cargo
//! test on every commit) and `fuzz/dict/<target>.dict`.

use std::path::{Path, PathBuf};

/// The repo's `fuzz/` directory, or `EEX_FUZZ_DIR`.
pub fn fuzz_dir() -> PathBuf {
    std::env::var_os("EEX_FUZZ_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz"),
        PathBuf::from,
    )
}

pub fn seeds_dir(target: &str) -> PathBuf {
    fuzz_dir().join("corpus").join(target)
}

pub fn regressions_dir(target: &str) -> PathBuf {
    fuzz_dir().join("regressions").join(target)
}

pub fn dict_path(target: &str) -> PathBuf {
    fuzz_dir().join("dict").join(format!("{target}.dict"))
}

/// Every file in `dir`, sorted by name so a replay is in a fixed order.
pub fn read_dir(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, Vec<u8>)> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (!name.starts_with('.'))
                .then(|| std::fs::read(e.path()).ok().map(|b| (name, b)))
                .flatten()
        })
        .collect();
    out.sort();
    out
}

/// FNV-1a 64: the same on every platform and toolchain.
pub fn fnv(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// A stable file name for an input.
pub fn hash_name(data: &[u8]) -> String {
    format!("{:016x}", fnv(data))
}
