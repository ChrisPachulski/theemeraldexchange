//! Fuzz harness for every parser of bytes these services did not produce.
//!
//! [`targets::ALL`] is the one registry. Three drivers share it:
//! - `cargo test -p emerald-fuzz`: every seed and past failure, then a
//!   fixed-seed burst per target (about a minute; CI runs it on every commit);
//! - `fuzz-stable`: the same engine for as long as it is given, on stable Rust;
//! - `/fuzz`: the libFuzzer (coverage-guided) binary, run by `scripts/fuzz.sh`.

pub mod corpus;
pub mod engine;
pub mod r#gen;
pub mod guard;
pub mod runner;
pub mod targets;
