//! softtuner: a software stand-in for an HDHomeRun network tuner, for
//! development and tests only. It answers the device's published HTTP
//! interface (and a minimal Xtream live path), replays recorded transport
//! streams in real time as an endless broadcast, and injects scripted faults.
//! See README.md for the config and fault-plan schema.

pub mod config;
pub mod discovery;
pub mod fault;
pub mod media;
pub mod replay;
mod server;
pub mod synth;
pub mod truth;
pub mod ts;
pub mod whole;

pub use config::{Channel, Config, Join, WholeFrequency, Xtream};
pub use fault::{Clock, Fault, FaultPlan, Kind, PullMode, Resume};
pub use server::{Handle, Tuner, TunerUse};
pub use truth::{Event, GroundTruth, Interval, State};

/// The exit code of the binary when a `die` fault fires.
pub const DIE_EXIT_CODE: i32 = 86;
