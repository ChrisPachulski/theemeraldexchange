//! The seam for the `layout.set` change kind: where a module that keeps the
//! app's layout document plugs in. Nothing here works yet, by design: while
//! [`available`] is false the kind is neither advertised nor accepted.
//!
//! To connect `crate::layout`:
//!
//! 1. `available` returns true.
//! 2. `current` returns the household's current revision, from
//!    `layout::get(household)`. Records name revisions, not documents.
//! 3. `set` calls `layout::set(actor, doc)`; its error becomes a
//!    [`super::refused`] carrying the validation message.
//! 4. `revert` calls `layout::revert(actor, rev)`. It is asked for revision 0
//!    when there was no document before the change.
//!
//! Scopes, the daily limit, the change record, undo and the activity log come
//! from `super::changes`. The change is not destructive: the module keeps its
//! revisions, and an undo is one call.

use serde_json::Value;

use super::store::Actor;
use super::{Fail, refused};
use crate::AppState;

pub fn available() -> bool {
    false
}

fn missing() -> Fail {
    refused("kind_unavailable", "This server has no layout document.")
}

pub async fn current(_st: &AppState) -> Result<u64, Fail> {
    Err(missing())
}

pub async fn set(_st: &AppState, _actor: &Actor, _doc: &Value) -> Result<u64, Fail> {
    Err(missing())
}

pub async fn revert(_st: &AppState, _actor: &Actor, _rev: u64) -> Result<u64, Fail> {
    Err(missing())
}
