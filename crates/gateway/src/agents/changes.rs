//! The change kinds and their life: proposed, applied or waiting for an
//! admin, undone.
//!
//! - `suggestions.hide`: the household never gets this title suggested. One
//!   row in the household's veto list; the library is not touched.
//! - `suggestions.unhide`: takes that row out again. Destructive, because the
//!   row may be a person's old decision: an admin approves it first. Refused
//!   while a member dislikes the title, as the feedback route refuses it.
//! - `layout.set`: see [`super::layout_seam`].
//!
//! A kind has a `plan` (may it happen, and what is the state on both sides),
//! an `apply` and a `revert`. The record is written before the change, so a
//! crash between the two leaves a change that can still be undone: applying
//! or reverting what is already so does nothing.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::store::{Actor, Change, Scope, Status};
use super::{Agent, AgentState, Fail, admin_actor, layout_seam, refused};
use crate::AppState;
use crate::recommender;
use crate::stores::{Kind as MediaKind, positive_int, sanitize_title};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    #[serde(rename = "suggestions.hide")]
    Hide,
    #[serde(rename = "suggestions.unhide")]
    Unhide,
    #[serde(rename = "layout.set")]
    LayoutSet,
}

/// A title as the veto list names it.
struct Title {
    kind: MediaKind,
    id: u64,
    name: String,
}

fn title(params: &Value) -> Result<Title, Fail> {
    let bad = |m: &str| refused("invalid_params", m);
    Ok(Title {
        kind: params
            .get("type")
            .and_then(Value::as_str)
            .and_then(MediaKind::parse)
            .ok_or_else(|| bad("params.type must be \"movie\" or \"tv\"."))?,
        id: params
            .get("tmdbId")
            .and_then(positive_int)
            .ok_or_else(|| bad("params.tmdbId must be a positive whole number."))?,
        name: match params.get("title") {
            None => String::new(),
            Some(Value::String(s)) => sanitize_title(s),
            Some(_) => return Err(bad("params.title must be a string.")),
        },
    })
}

impl Kind {
    const ALL: [Kind; 3] = [Kind::Hide, Kind::Unhide, Kind::LayoutSet];

    /// The kinds this server can carry out and `may` allows.
    pub fn offered(may: impl Fn(Kind) -> bool) -> Vec<Kind> {
        Kind::ALL
            .into_iter()
            .filter(|k| k.available() && may(*k))
            .collect()
    }

    fn available(self) -> bool {
        self != Kind::LayoutSet || layout_seam::available()
    }

    pub fn read_scope(self) -> Scope {
        match self {
            Kind::Hide | Kind::Unhide => Scope::LibraryRead,
            Kind::LayoutSet => Scope::LayoutRead,
        }
    }

    pub fn write_scope(self) -> Scope {
        match self {
            Kind::Hide | Kind::Unhide => Scope::LibraryWrite,
            Kind::LayoutSet => Scope::LayoutWrite,
        }
    }

    /// Waits for an admin.
    fn destructive(self) -> bool {
        self == Kind::Unhide
    }

    /// For the agent: what it does and the params it takes.
    pub fn describe(self) -> &'static str {
        match self {
            Kind::Hide => {
                "suggestions.hide: never suggest a title to this household. Applied at once. params: {\"type\": \"movie\"|\"tv\", \"tmdbId\": number, \"title\"?: string}"
            }
            Kind::Unhide => {
                "suggestions.unhide: allow a hidden title to be suggested again. Waits for an admin. params: {\"type\": \"movie\"|\"tv\", \"tmdbId\": number}"
            }
            Kind::LayoutSet => {
                "layout.set: replace the app's layout document. Applied at once. params: {\"doc\": object}"
            }
        }
    }

    /// The params as they are kept: what the kind reads and nothing else.
    fn read_params(self, params: &Value) -> Result<Value, Fail> {
        if self == Kind::LayoutSet {
            let doc = params.get("doc").filter(|d| d.is_object());
            let doc =
                doc.ok_or_else(|| refused("invalid_params", "params.doc must be an object."))?;
            return Ok(json!({ "doc": doc }));
        }
        let t = title(params)?;
        Ok(json!({ "type": t.kind, "tmdbId": t.id, "title": t.name }))
    }

    /// Whether the change may happen now, and the state before and after it.
    async fn plan(self, st: &AppState, params: &Value) -> Result<(Value, Value), Fail> {
        if self == Kind::LayoutSet {
            let rev = layout_seam::current(st).await?;
            return Ok((json!({ "rev": rev }), json!({ "rev": null })));
        }
        let t = title(params)?;
        let vetoes = st.stores.rejections.get().await?;
        let row = vetoes.kind(t.kind).iter().find(|e| e.id == t.id);
        match (self, row) {
            (Kind::Hide, None) => Ok((json!({ "hidden": false }), json!({ "hidden": true }))),
            (Kind::Hide, Some(_)) => Err(refused("no_change", "That title is already hidden.")),
            (_, None) => Err(refused("no_change", "That title is not hidden.")),
            (_, Some(row)) => {
                if disliked(st, &t).await? {
                    return Err(still_disliked());
                }
                Ok((
                    json!({ "hidden": true, "title": row.title }),
                    json!({ "hidden": false }),
                ))
            }
        }
    }

    /// Carry `change` out. Returns its `after`.
    async fn apply(self, st: &AppState, by: &auth::Principal, c: &Change) -> Result<Value, Fail> {
        match self {
            Kind::Hide | Kind::Unhide => {
                set_hidden(st, by, title(&c.params)?, self == Kind::Hide).await?;
                Ok(c.after.clone())
            }
            Kind::LayoutSet => {
                let rev = layout_seam::set(st, &c.actor, &c.params["doc"]).await?;
                Ok(json!({ "rev": rev }))
            }
        }
    }

    /// Put back what `change` replaced.
    async fn revert(
        self,
        st: &AppState,
        by: &auth::Principal,
        actor: &Actor,
        c: &Change,
    ) -> Result<(), Fail> {
        match self {
            Kind::Hide => set_hidden(st, by, title(&c.params)?, false).await,
            Kind::Unhide => {
                let mut t = title(&c.params)?;
                t.name = c.before["title"].as_str().unwrap_or_default().to_string();
                set_hidden(st, by, t, true).await
            }
            Kind::LayoutSet => {
                if c.after["rev"].as_u64() != Some(layout_seam::current(st).await?) {
                    return Err(refused(
                        "changed_since",
                        "The layout has changed since; undo the later change first.",
                    ));
                }
                let rev = c.before["rev"].as_u64().unwrap_or_default();
                layout_seam::revert(st, actor, rev).await.map(|_| ())
            }
        }
    }
}

/// Any member: no sub is empty.
async fn disliked(st: &AppState, t: &Title) -> Result<bool, Fail> {
    let feedback = &st.stores.feedback;
    Ok(feedback.another_user_dislikes("", t.kind, t.id).await?)
}

fn still_disliked() -> Fail {
    refused(
        "member_dislikes",
        "Someone in the household dislikes that title, so it stays hidden.",
    )
}

/// One row of the household's veto list, under the locks the feedback route
/// takes, and mirrored to the local recommender as it does.
async fn set_hidden(
    st: &AppState,
    by: &auth::Principal,
    t: Title,
    hidden: bool,
) -> Result<(), Fail> {
    let _mutation = st.stores.feedback_writes.read().await;
    let work = async {
        let vetoes = &st.stores.rejections;
        if vetoes.ids(t.kind).await?.contains(&t.id) == hidden {
            return Ok(());
        }
        if hidden {
            vetoes.add(t.kind, t.id, &t.name).await?;
        } else if disliked(st, &t).await? {
            return Err(still_disliked());
        } else {
            vetoes.remove(t.kind, t.id).await?;
        }
        if st.config.use_local_recommender {
            let caller = recommender::Caller {
                principal: by.clone(),
                req_id: None,
            };
            if hidden {
                recommender::post_rejection(st, t.kind, t.id, Some(&caller));
            } else {
                recommender::post_clear_rejection(st, t.kind, t.id, Some(&caller));
            }
        }
        Ok(())
    };
    st.item_locks.run((t.kind, t.id), work).await
}

// --- the life of a change -------------------------------------------------------

/// Run on a task of its own, one at a time: a client that hangs up cannot
/// stop a change between its record and its effect.
async fn alone<F, Fut>(st: &AgentState, f: F) -> Result<Change, Fail>
where
    F: FnOnce(AgentState) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Change, Fail>> + Send,
{
    let st = st.clone();
    let work = tokio::spawn(async move {
        let agents = st.agents.clone();
        let _one = agents.writes.lock().await;
        f(st).await
    });
    work.await.unwrap_or_else(|e| {
        tracing::error!(event = "agents", error = %e, "change task failed");
        Err(Fail::Internal)
    })
}

impl AgentState {
    async fn change(&self, id: &str) -> Result<Change, Fail> {
        let file = self.agents.store.get().await?;
        file.change(id)
            .cloned()
            .ok_or_else(|| refused("not_found", "There is no such change."))
    }

    /// Rewrite the record of `c`.
    async fn save(&self, c: &Change) -> Result<(), Fail> {
        let store = &self.agents.store;
        Ok(store
            .update(|f| {
                let mut next = f.clone();
                *next.change_mut(&c.id)? = c.clone();
                Some(next)
            })
            .await?)
    }

    async fn record_change(&self, actor: &Actor, action: &str, c: &Change) {
        let detail = json!({ "action": action, "changeId": c.id, "kind": c.kind });
        self.record(actor, "change", detail).await;
    }

    /// Apply `c`, whose record already says applied. On failure the record
    /// goes to `otherwise`.
    async fn carry_out(
        &self,
        by: &auth::Principal,
        mut c: Change,
        otherwise: Change,
    ) -> Result<Change, Fail> {
        match c.kind.apply(&self.app, by, &c).await {
            Ok(after) => {
                if after != c.after {
                    c.after = after;
                    self.save(&c).await?;
                }
                Ok(c)
            }
            Err(e) => {
                self.save(&otherwise).await?;
                self.record_change(&c.actor, "failed", &c).await;
                Err(e)
            }
        }
    }
}

pub async fn propose(
    st: &AgentState,
    agent: &Agent,
    kind: Kind,
    params: Value,
) -> Result<Change, Fail> {
    if !kind.available() {
        return Err(refused(
            "kind_unavailable",
            "This server does not offer that kind of change.",
        ));
    }
    let params = kind.read_params(&params)?;
    let agent = agent.clone();
    alone(st, move |st| async move {
        let (before, after) = kind.plan(&st.app, &params).await?;
        let change = Change {
            id: ulid::Ulid::generate().to_string(),
            kind,
            params,
            destructive: kind.destructive(),
            status: if kind.destructive() {
                Status::Pending
            } else {
                Status::Applied
            },
            actor: agent.actor(),
            created_at: auth::now_iso(),
            before,
            after,
            decided_by: None,
            decided_at: None,
            undone_by: None,
            undone_at: None,
        };
        let mut charged = Ok(());
        st.agents
            .store
            .update(|f| {
                let mut next = f.clone();
                charged = next.propose(&agent.token.id, change.clone());
                charged.is_ok().then_some(next)
            })
            .await?;
        charged?;
        if change.status == Status::Pending {
            st.record_change(&change.actor, "proposed", &change).await;
            return Ok(change);
        }
        let failed = Change {
            status: Status::Failed,
            ..change.clone()
        };
        let change = st.carry_out(&agent.principal, change, failed).await?;
        st.record_change(&change.actor, "applied", &change).await;
        Ok(change)
    })
    .await
}

/// An admin's answer to a pending change. Approving plans it again: the state
/// may have moved while it waited, and a refusal leaves it pending.
pub async fn decide(
    st: &AgentState,
    admin: auth::Principal,
    id: String,
    approve: bool,
) -> Result<Change, Fail> {
    alone(st, move |st| async move {
        let pending = st.change(&id).await?;
        if pending.status != Status::Pending {
            return Err(refused("not_pending", "That change is not waiting."));
        }
        let by = admin_actor(&admin);
        let mut c = Change {
            decided_by: Some(by.clone()),
            decided_at: Some(auth::now_iso()),
            ..pending.clone()
        };
        if !approve {
            c.status = Status::Rejected;
            st.save(&c).await?;
            st.record_change(&by, "rejected", &c).await;
            return Ok(c);
        }
        (c.before, c.after) = c.kind.plan(&st.app, &c.params).await?;
        c.status = Status::Applied;
        st.save(&c).await?;
        let c = st.carry_out(&admin, c, pending).await?;
        st.record_change(&by, "approved", &c).await;
        Ok(c)
    })
    .await
}

/// Undo an applied change: any for an admin, its own for an agent. It costs
/// an agent nothing of its daily limit, so a mistake can always be put right.
pub async fn undo(
    st: &AgentState,
    principal: auth::Principal,
    by: Actor,
    id: String,
) -> Result<Change, Fail> {
    alone(st, move |st| async move {
        let mut c = st.change(&id).await?;
        if matches!(by, Actor::Agent { .. }) && c.actor != by {
            return Err(refused(
                "not_yours",
                "An agent can undo only the changes it made.",
            ));
        }
        if c.status != Status::Applied {
            return Err(refused("not_applied", "That change is not in effect."));
        }
        c.kind.revert(&st.app, &principal, &by, &c).await?;
        c.status = Status::Undone;
        c.undone_by = Some(by.clone());
        c.undone_at = Some(auth::now_iso());
        st.save(&c).await?;
        st.record_change(&by, "undone", &c).await;
        Ok(c)
    })
    .await
}
