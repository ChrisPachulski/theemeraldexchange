//! Emerald Studio mover: imports a customer's Vimeo OTT export (videos, members, renewal dates), repairing broken rows and reporting every decision.
//!
//! Entry point: [`run_move`]. See the crate README for the rules.
#![warn(missing_docs)]

pub mod apply;
pub mod bundle;
pub mod catalog;
pub mod check;
pub mod csv;
pub mod dates;
pub mod ids;
pub mod model;
pub mod money;
pub mod mover;
pub mod people;
pub mod report;

pub use bundle::{Bundle, DirBundle, MemBundle};
pub use model::ImportPlan;
pub use mover::{Options, run_move};
pub use report::MoveReport;
