//! `layout.set`: the change kind over [`crate::layout`], which validates a
//! document, keeps its revisions and names who made each.
//!
//! Scopes, the daily limit, the change record, undo and the activity log come
//! from [`super::changes`]. The change is not destructive: the module keeps
//! the revision before it, and an undo is one call.
//!
//! A record holds the document on both sides of the change, and an undo
//! compares documents: after the later of two changes is undone, the earlier
//! one can be too, although the revision number has moved on.

use serde_json::{Value, json};

use super::store::Actor;
use super::{Fail, refused};
use crate::AppState;
use crate::layout::{self, Current, Error};

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        match e {
            Error::Db(e) => {
                tracing::error!(event = "agents", error = %e, "layout store failed");
                Fail::Internal
            }
            e => refused(e.code(), e.to_string()),
        }
    }
}

fn who(actor: &Actor) -> layout::Actor {
    match actor {
        Actor::Agent { name, .. } => layout::Actor::Agent(name.clone()),
        Actor::Admin { id, .. } => layout::Actor::Member(id.clone()),
    }
}

/// The state before and after setting `doc`, which is judged here, before
/// anything is recorded. The new revision has no number yet.
pub async fn plan(st: &AppState, doc: &Value) -> Result<(Value, Value), Fail> {
    let doc = layout::normalize(doc)?;
    let now = layout::get(&st.auth.pool).await?;
    Ok((json!(now), json!({ "rev": null, "doc": doc })))
}

/// Carry out a plan. Refused when someone changed the layout since it was
/// made, so the record's `before` is what the change really replaced.
pub async fn set(
    st: &AppState,
    actor: &Actor,
    before: &Value,
    after: &Value,
) -> Result<Value, Fail> {
    let doc = &after["doc"];
    let from = before["rev"].as_i64();
    let rev = layout::set_from(&st.auth.pool, &who(actor), doc, from).await?;
    Ok(json!({ "rev": rev, "doc": doc }))
}

/// Put back the document before the change, unless the layout is no longer
/// what the change made it.
pub async fn revert(
    st: &AppState,
    actor: &Actor,
    before: &Value,
    after: &Value,
) -> Result<(), Fail> {
    let Current { rev, doc } = layout::get(&st.auth.pool).await?;
    if doc != after["doc"] {
        return Err(Error::Moved.into());
    }
    layout::set_from(&st.auth.pool, &who(actor), &before["doc"], Some(rev)).await?;
    Ok(())
}
