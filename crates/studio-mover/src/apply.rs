//! The apply contract: turning a plan into idempotent upserts.
//!
//! Every entity has a stable id and a content hash. Applying a plan means
//! "make the target hold exactly this content under this id". Applying the
//! same plan twice changes nothing; applying a newer plan of the same
//! customer updates the entities whose content changed and creates the new
//! ones. Nothing is ever deleted by the mover: entities that were in the
//! previous plan but are not in the new one are listed as `absent`.

use crate::model::ImportPlan;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// One upsert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Op {
    /// `video`, `collection`, `product`, `plan`, `member`, `subscription`
    /// or `purchase`.
    pub kind: String,
    /// Stable id.
    pub id: String,
    /// SHA-256 of the entity's canonical JSON.
    pub content_hash: String,
    /// `create`, `update` or `unchanged` relative to the previous plan.
    pub change: String,
    /// `true` when the entity has `needs_human` reasons: a target must hold
    /// it for review, not make it live.
    pub hold_for_review: bool,
}

/// The upserts for a plan, and what the previous plan had that this lacks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ApplyOps {
    /// Tenant.
    pub tenant: String,
    /// One op per entity of the plan, in dependency order.
    pub ops: Vec<Op>,
    /// Ids (with kind) in the previous plan but not in this one.
    pub absent: Vec<(String, String)>,
    /// Counts by change.
    pub summary: BTreeMap<String, u64>,
}

fn hash<T: Serialize>(t: &T) -> String {
    let bytes = serde_json::to_vec(t).unwrap_or_default();
    let d = Sha256::digest(&bytes);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn index(plan: &ImportPlan) -> Vec<(&'static str, String, String, bool)> {
    let mut v = Vec::new();
    macro_rules! each {
        ($kind:literal, $list:expr) => {
            for e in $list {
                v.push(($kind, e.id.clone(), hash(e), !e.needs_human.is_empty()));
            }
        };
    }
    each!("product", &plan.products);
    each!("plan", &plan.plans);
    each!("video", &plan.videos);
    each!("collection", &plan.collections);
    each!("member", &plan.members);
    each!("subscription", &plan.subscriptions);
    each!("purchase", &plan.purchases);
    v
}

/// Compute the upserts for `new`, relative to `previous` if there is one.
pub fn plan_ops(previous: Option<&ImportPlan>, new: &ImportPlan) -> ApplyOps {
    let prev: BTreeMap<(String, String), String> = previous
        .map(|p| {
            index(p)
                .into_iter()
                .map(|(k, id, h, _)| ((k.to_string(), id), h))
                .collect()
        })
        .unwrap_or_default();
    let mut out = ApplyOps {
        tenant: new.tenant.clone(),
        ..Default::default()
    };
    let mut seen = std::collections::BTreeSet::new();
    for (kind, id, h, hold) in index(new) {
        let key = (kind.to_string(), id.clone());
        let change = match prev.get(&key) {
            None => "create",
            Some(old) if *old == h => "unchanged",
            Some(_) => "update",
        };
        *out.summary.entry(change.to_string()).or_insert(0) += 1;
        seen.insert(key);
        out.ops.push(Op {
            kind: kind.to_string(),
            id,
            content_hash: h,
            change: change.to_string(),
            hold_for_review: hold,
        });
    }
    for key in prev.keys() {
        if !seen.contains(key) {
            out.absent.push(key.clone());
        }
    }
    out.summary.insert("absent".into(), out.absent.len() as u64);
    out
}

/// A target that plans can be applied to.
pub trait ApplyTarget {
    /// Make the target hold `content_hash` under (`kind`, `id`). Must be
    /// idempotent.
    fn upsert(&mut self, op: &Op);
}

/// An in-memory target, used to prove the contract in tests.
#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub struct MemoryTarget {
    /// (kind, id) -> content hash.
    pub held: BTreeMap<(String, String), String>,
    /// Number of writes that changed something.
    pub writes: u64,
}

impl ApplyTarget for MemoryTarget {
    fn upsert(&mut self, op: &Op) {
        let key = (op.kind.clone(), op.id.clone());
        if self.held.get(&key) != Some(&op.content_hash) {
            self.held.insert(key, op.content_hash.clone());
            self.writes += 1;
        }
    }
}

/// Apply every op to a target.
pub fn apply(target: &mut dyn ApplyTarget, ops: &ApplyOps) {
    for op in &ops.ops {
        target.upsert(op);
    }
}
