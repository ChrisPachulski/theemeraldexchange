//! Does a server speak Emerald? This asks it over HTTP, as a client would, and
//! holds every answer to `spec/openapi.yaml`. It knows nothing else about the
//! server: see `spec/CONTRACT.md`, section 9.

pub mod contract;
mod core;
mod report;
mod wire;

pub use contract::Contract;
pub use report::{Check, Outcome, Report, Verdict};

/// Run the Core checks against the server at `base` as the member `token`
/// belongs to. Err: the checks could not start.
pub async fn check_core(base: &str, token: &str) -> Result<Report, String> {
    Ok(core::run(&wire::Wire::new(base, token)?).await)
}
