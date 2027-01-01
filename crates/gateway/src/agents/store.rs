//! Agent tokens and change records, in agents.json beside server.db.
//!
//! A token's secret is `eexa_<id>_<43 random characters>`; only its SHA-256
//! is kept. Both live in one file so that a change and its charge against the
//! token's daily limit are one write.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use indexmap::IndexMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::changes::Kind;
use super::{Fail, refused};

const PREFIX: &str = "eexa_";
/// Dead tokens make room for new ones past this; live ones are never dropped.
const MAX_TOKENS: usize = 100;
/// Settled changes make room past this; pending ones are never dropped.
const MAX_CHANGES: usize = 1000;
const MAX_PENDING: usize = 200;
const DAY_SECS: i64 = 24 * 60 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    #[serde(rename = "library:read")]
    LibraryRead,
    #[serde(rename = "library:write")]
    LibraryWrite,
    #[serde(rename = "layout:read")]
    LayoutRead,
    #[serde(rename = "layout:write")]
    LayoutWrite,
    #[serde(rename = "live:read")]
    LiveRead,
    #[serde(rename = "live:write")]
    LiveWrite,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::LibraryRead => "library:read",
            Scope::LibraryWrite => "library:write",
            Scope::LayoutRead => "layout:read",
            Scope::LayoutWrite => "layout:write",
            Scope::LiveRead => "live:read",
            Scope::LiveWrite => "live:write",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Token {
    pub id: String,
    pub name: String,
    /// SHA-256 of the whole secret, hex.
    hash: String,
    pub scopes: Vec<Scope>,
    daily_change_limit: u64,
    /// The admin it acts for.
    pub created_by: String,
    created_at: String,
    expires_at: String,
    pub revoked_at: Option<String>,
    /// Unix seconds of the changes proposed in the last 24 hours.
    #[serde(default)]
    change_times: Vec<i64>,
}

fn hash(secret: &str) -> String {
    Sha256::digest(secret.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Token {
    /// A new token and its secret, which is never readable again.
    pub fn mint(
        name: String,
        scopes: Vec<Scope>,
        days: u64,
        daily_change_limit: u64,
        created_by: &str,
    ) -> (Token, String) {
        let id = ulid::Ulid::generate().to_string();
        let random = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let secret = format!("{PREFIX}{id}_{random}");
        let expires = chrono::Utc::now() + chrono::TimeDelta::days(days as i64);
        let token = Token {
            id,
            name,
            hash: hash(&secret),
            scopes,
            daily_change_limit,
            created_by: created_by.to_string(),
            created_at: auth::now_iso(),
            // now_iso's own format: the two compare as strings.
            expires_at: expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            revoked_at: None,
            change_times: vec![],
        };
        (token, secret)
    }

    pub fn status(&self, now: &str) -> &'static str {
        if self.revoked_at.is_some() {
            "revoked"
        } else if self.expires_at.as_str() <= now {
            "expired"
        } else {
            "active"
        }
    }

    pub fn has(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }

    fn used(&self, now: i64) -> usize {
        self.change_times
            .iter()
            .filter(|t| now - **t < DAY_SECS)
            .count()
    }

    /// What an admin sees: everything but the hash.
    pub fn public(&self, now: &str) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "scopes": self.scopes,
            "status": self.status(now),
            "dailyChangeLimit": self.daily_change_limit,
            "changesLast24h": self.used(chrono::Utc::now().timestamp()),
            "createdAt": self.created_at,
            "expiresAt": self.expires_at,
            "revokedAt": self.revoked_at,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Actor {
    /// A token, by its id and name.
    Agent { id: String, name: String },
    /// A member, by their sub and name.
    Admin { id: String, name: String },
}

impl Actor {
    pub fn is_agent(&self, token_id: &str) -> bool {
        matches!(self, Actor::Agent { id, .. } if id == token_id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Waiting for an admin.
    Pending,
    Applied,
    Rejected,
    Undone,
    /// Applying it failed; nothing changed.
    Failed,
}

impl Status {
    pub fn parse(s: &str) -> Option<Status> {
        serde_json::from_value(s.into()).ok()
    }
}

/// One proposed change: who, when, what, and the state on both sides of it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub id: String,
    pub kind: Kind,
    pub params: Value,
    pub destructive: bool,
    pub status: Status,
    pub actor: Actor,
    pub created_at: String,
    pub before: Value,
    pub after: Value,
    /// The admin who approved or rejected it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<Actor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_by: Option<Actor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct File {
    /// Oldest first, both.
    pub tokens: Vec<Token>,
    changes: Vec<Change>,
}

/// A row that does not read is dropped and logged: a token that cannot be
/// checked must not open anything.
pub fn parse(raw: IndexMap<String, Value>) -> File {
    fn rows<T: DeserializeOwned>(raw: &IndexMap<String, Value>, key: &str) -> Vec<T> {
        raw.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| {
                serde_json::from_value(v.clone())
                    .inspect_err(|e| {
                        tracing::warn!(event = "agents", key, error = %e, "unreadable row dropped");
                    })
                    .ok()
            })
            .collect()
    }
    File {
        tokens: rows(&raw, "tokens"),
        changes: rows(&raw, "changes"),
    }
}

impl File {
    pub fn token_for(&self, secret: &str) -> Option<&Token> {
        let (id, _) = secret.strip_prefix(PREFIX)?.split_once('_')?;
        // The hashes of two secrets: how far they agree tells a caller nothing.
        self.tokens
            .iter()
            .find(|t| t.id == id && t.hash == hash(secret))
    }

    /// False when the file is full of live tokens.
    pub fn add_token(&mut self, token: Token, now: &str) -> bool {
        if self.tokens.len() >= MAX_TOKENS {
            let Some(dead) = self.tokens.iter().position(|t| t.status(now) != "active") else {
                return false;
            };
            self.tokens.remove(dead);
        }
        self.tokens.push(token);
        true
    }

    pub fn change(&self, id: &str) -> Option<&Change> {
        self.changes.iter().find(|c| c.id == id)
    }

    pub fn change_mut(&mut self, id: &str) -> Option<&mut Change> {
        self.changes.iter_mut().find(|c| c.id == id)
    }

    pub fn recent_changes(&self, limit: usize, keep: impl Fn(&Change) -> bool) -> Vec<&Change> {
        self.changes
            .iter()
            .rev()
            .filter(|c| keep(c))
            .take(limit)
            .collect()
    }

    /// Charge `token_id` for one change and record it. The token is judged
    /// again here: it may have been revoked since the call came in.
    pub fn propose(&mut self, token_id: &str, change: Change) -> Result<(), Fail> {
        let now = chrono::Utc::now().timestamp();
        let token = self
            .tokens
            .iter_mut()
            .find(|t| t.id == token_id && t.status(&auth::now_iso()) == "active")
            .ok_or_else(|| refused("token_revoked", "This token is no longer active."))?;
        token.change_times.retain(|t| now - *t < DAY_SECS);
        if token.change_times.len() as u64 >= token.daily_change_limit {
            return Err(refused(
                "daily_limit",
                format!(
                    "This token may propose {} changes in 24 hours and has used them all.",
                    token.daily_change_limit
                ),
            ));
        }
        let pending = |c: &Change| c.status == Status::Pending;
        if pending(&change) && self.changes.iter().filter(|c| pending(c)).count() >= MAX_PENDING {
            return Err(refused(
                "too_many_pending",
                "Too many changes are waiting for an admin.",
            ));
        }
        token.change_times.push(now);
        self.changes.push(change);
        if self.changes.len() > MAX_CHANGES
            && let Some(old) = self.changes.iter().position(|c| !pending(c))
        {
            self.changes.remove(old);
        }
        Ok(())
    }
}
