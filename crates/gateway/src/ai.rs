//! Bring your own AI: which provider, model and key the suggestions feature
//! uses for a member, and how much it may spend.
//!
//! GET/PUT/DELETE /api/settings/ai            the caller's own choice
//! POST           /api/settings/ai/test       one minimal call with it
//! GET/PUT        /api/settings/ai/household  the household's defaults (admin)
//! POST           /api/settings/ai/household/test
//!
//! Nothing here turns external ranking on: ALLOW_EXTERNAL_RANKING still does.
//! With nothing stored, a member uses Anthropic, SUGGESTIONS_MODEL and the key
//! saved at /api/settings/anthropic-key, without any cap.
//!
//! The choices are JSON documents in server.db's server_state. A key is
//! encrypted like the Anthropic key, bound to its owner and to the address it
//! was entered for, so it can not be sent anywhere else. A member's Anthropic
//! key stays in user_api_keys, where the older route finds it.
//!
//! A cap counts the last 30 days of the usage log, the window /api/usage
//! shows, and is read before each call.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;

use crate::AppState;
use crate::routes::{err, expected_sub};
use crate::stores;
use crate::suggestions::prompt;
use crate::usage;

pub mod provider;

use provider::{Prices, Provider, Target};

const BODY_LIMIT: usize = 8 * 1024;
const MAX_CAP_CENTS: u64 = 10_000_000;
const MAX_LOCAL_URLS: usize = 16;
const HOUSEHOLD: &str = "ai/household";

/// The server_state row of one member's choice.
pub(crate) fn member_row(sub: &str) -> String {
    format!("ai/member/{sub}")
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Choice {
    /// None: nothing chosen, so the next default applies.
    provider: Option<Provider>,
    model: Option<String>,
    base_url: Option<String>,
    prices: Option<Prices>,
    key_ciphertext: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Member {
    #[serde(flatten)]
    choice: Choice,
    monthly_cap_cents: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Household {
    #[serde(flatten)]
    choice: Choice,
    members_may_bring_own: bool,
    monthly_cap_cents: Option<u64>,
    allowed_local_urls: Vec<String>,
}

impl Default for Household {
    fn default() -> Self {
        Household {
            choice: Choice::default(),
            members_may_bring_own: true,
            monthly_cap_cents: None,
            allowed_local_urls: vec![],
        }
    }
}

// --- storage ---------------------------------------------------------------------------

/// A document that does not parse is an error, never the open defaults: it
/// may have held a cap.
async fn load<T: Default + serde::de::DeserializeOwned>(
    pool: &SqlitePool,
    row: &str,
) -> Result<T, sqlx::Error> {
    let text: Option<String> = sqlx::query_scalar("SELECT value FROM server_state WHERE key = ?")
        .bind(row)
        .fetch_optional(pool)
        .await?;
    match text {
        Some(t) => serde_json::from_str(&t).map_err(|e| sqlx::Error::Decode(e.into())),
        None => Ok(T::default()),
    }
}

async fn save<T: Serialize>(pool: &SqlitePool, row: &str, doc: &T) -> Result<(), sqlx::Error> {
    let text = serde_json::to_string(doc).map_err(|e| sqlx::Error::Encode(e.into()))?;
    sqlx::query(
        "INSERT INTO server_state (key, value, ts) VALUES (?, ?, datetime('now')) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, ts = excluded.ts",
    )
    .bind(row)
    .bind(text)
    .execute(pool)
    .await?;
    Ok(())
}

/// What a stored key is encrypted for: whose it is and where it may go.
fn binding(row: &str, c: &Choice) -> String {
    let provider = c.provider.map_or("", Provider::as_str);
    format!("{row}\n{provider}\n{}", c.base_url.as_deref().unwrap_or(""))
}

fn stored_key(st: &AppState, row: &str, c: &Choice) -> Option<String> {
    let secret = &st.config.auth.session_secret;
    stores::open_key(secret, &binding(row, c), c.key_ciphertext.as_deref()?)
}

async fn anthropic_key(st: &AppState, sub: &str) -> Result<Option<String>, sqlx::Error> {
    let key = stores::api_key(&st.auth.pool, &st.config.auth.session_secret, sub).await?;
    Ok(key.filter(|k| k.starts_with(stores::API_KEY_PREFIX)))
}

// --- which provider a member gets ------------------------------------------------------

pub struct Resolved {
    pub target: Target,
    /// "member", "household" or "server" (nothing chosen anywhere).
    source: &'static str,
    member_cap: Option<u64>,
    household_cap: Option<u64>,
}

pub enum Unavailable {
    KeyRequired {
        may_bring_own: bool,
    },
    /// The administrator no longer allows that local address.
    BaseUrl,
}

impl Unavailable {
    fn code(&self) -> &'static str {
        match self {
            Unavailable::KeyRequired { .. } => "api_key_required",
            Unavailable::BaseUrl => "base_url_not_allowed",
        }
    }
}

fn target(
    c: &Choice,
    model: String,
    key: Option<String>,
    allowed: &[String],
) -> Result<Target, Unavailable> {
    let provider = c.provider.unwrap_or(Provider::Anthropic);
    let mut local = false;
    if provider == Provider::OpenaiCompatible {
        let url = c.base_url.as_deref().unwrap_or_default();
        local = provider::on_allowed_origin(url, allowed);
        if !local && check_base_url(url, allowed).is_err() {
            return Err(Unavailable::BaseUrl);
        }
    }
    Ok(Target {
        provider,
        model,
        base_url: c.base_url.clone(),
        key,
        local,
        prices: c.prices,
    })
}

/// The household's own choice and key, whoever asks.
fn household_target(
    st: &AppState,
    h: &Household,
    own: Option<String>,
) -> Result<Target, Unavailable> {
    let c = &h.choice;
    let model = c
        .model
        .clone()
        .unwrap_or_else(|| st.config.suggestions_model.clone());
    let key = own.or_else(|| stored_key(st, HOUSEHOLD, c));
    if c.provider != Some(Provider::OpenaiCompatible) && key.is_none() {
        return Err(Unavailable::KeyRequired {
            may_bring_own: h.members_may_bring_own,
        });
    }
    target(c, model, key, &h.allowed_local_urls)
}

/// A member's own provider when they chose one and may; else the household's.
/// On Anthropic a member's own key is used before the household's.
pub async fn resolve(
    st: &AppState,
    sub: &str,
) -> Result<Result<Resolved, Unavailable>, sqlx::Error> {
    let pool = &st.auth.pool;
    let h: Household = load(pool, HOUSEHOLD).await?;
    let m: Member = load(pool, &member_row(sub)).await?;
    let own = m.choice.provider.filter(|_| h.members_may_bring_own);
    let (target, source) = match own {
        Some(Provider::OpenaiCompatible) => {
            let model = m.choice.model.clone().unwrap_or_default();
            let key = stored_key(st, &member_row(sub), &m.choice);
            let t = target(&m.choice, model, key, &h.allowed_local_urls);
            (t, "member")
        }
        Some(Provider::Anthropic) => {
            // Their own key pays for their own model; the household's key
            // only ever pays for the household's.
            let shared = h.choice.model.clone();
            let shared = shared.filter(|_| h.choice.provider == Some(Provider::Anthropic));
            let model = m
                .choice
                .model
                .clone()
                .or(shared)
                .unwrap_or_else(|| st.config.suggestions_model.clone());
            let t = match anthropic_key(st, sub).await? {
                Some(key) => target(&m.choice, model, Some(key), &[]),
                None => Err(Unavailable::KeyRequired {
                    may_bring_own: true,
                }),
            };
            (t, "member")
        }
        None => {
            let on_anthropic = h.choice.provider != Some(Provider::OpenaiCompatible);
            let key = if on_anthropic && h.members_may_bring_own {
                anthropic_key(st, sub).await?
            } else {
                None
            };
            let source = match h.choice.provider {
                Some(_) => "household",
                None => "server",
            };
            (household_target(st, &h, key), source)
        }
    };
    Ok(target.map(|target| Resolved {
        target,
        source,
        member_cap: m.monthly_cap_cents,
        household_cap: h.monthly_cap_cents,
    }))
}

// --- spending --------------------------------------------------------------------------

/// Why no call may be made now, as `_diag` fields, or None. `pending` is what
/// this request has spent and not logged yet.
pub async fn over_cap(st: &AppState, sub: &str, r: &Resolved, pending: f64) -> Option<Value> {
    if r.target.free() || (r.member_cap.is_none() && r.household_cap.is_none()) {
        return None;
    }
    if !r.target.priced() {
        return Some(json!({
            "reason": "ai_price_unknown",
            "hint": "a spending cap is set and this model has no prices, so its cost can not be counted",
        }));
    }
    let (mine, all) = spent(st, sub).await;
    // The household's total is the administrator's to see.
    if let Some(cap) = r.household_cap.filter(|c| all + pending >= *c as f64) {
        return Some(json!({
            "reason": "ai_cap_reached",
            "capScope": "household",
            "capCents": cap,
        }));
    }
    let cap = r.member_cap.filter(|c| mine + pending >= *c as f64)?;
    Some(json!({
        "reason": "ai_cap_reached",
        "capScope": "member",
        "capCents": cap,
        "spentCents": usage::cents(mine + pending),
    }))
}

/// The member's and the household's last 30 days, in cents.
async fn spent(st: &AppState, sub: &str) -> (f64, f64) {
    let rows = usage::summarize(&st.usage, usage::since()).await;
    let mine = rows.iter().find(|r| r.sub == sub);
    (
        mine.map_or(0.0, |r| r.cost_cents),
        rows.iter().map(|r| r.cost_cents).sum(),
    )
}

/// The cap a member set for themselves.
pub async fn member_cap(pool: &SqlitePool, sub: &str) -> Result<Option<u64>, sqlx::Error> {
    Ok(load::<Member>(pool, &member_row(sub))
        .await?
        .monthly_cap_cents)
}

/// `capCents` and `leftCents`, null without a cap.
pub fn cap_fields(cap: Option<u64>, spent: f64) -> [(&'static str, Value); 2] {
    let left = cap.map_or(Value::Null, |c| usage::cents((c as f64 - spent).max(0.0)));
    [("capCents", json!(cap)), ("leftCents", left)]
}

fn usage_json(cap: Option<u64>, spent: f64) -> Value {
    let mut v = json!({ "windowDays": 30, "spentCents": usage::cents(spent) });
    for (k, f) in cap_fields(cap, spent) {
        v[k] = f;
    }
    v
}

// --- reading a request -----------------------------------------------------------------

enum KeyChange {
    Keep,
    Clear,
    Set(String),
}

/// The address without its trailing slash. Public ones must be https, since
/// the key travels with every request.
fn check_base_url(raw: &str, allowed: &[String]) -> Result<String, &'static str> {
    let url = emerald_fetch::Url::parse(raw).map_err(|_| "invalid_base_url")?;
    let plain = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    if !plain || !matches!(url.scheme(), "http" | "https") || raw.len() > 512 {
        return Err("invalid_base_url");
    }
    if !provider::on_allowed_origin(raw, allowed) {
        emerald_fetch::check_public_url(&url).map_err(|_| "base_url_not_allowed")?;
        if url.scheme() != "https" {
            return Err("base_url_needs_https");
        }
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// Only addresses the guard refuses belong here: a public one would count as
/// free. The metadata addresses of cloud hosts hand out credentials.
fn local_origin(raw: &str) -> Option<String> {
    let url = emerald_fetch::Url::parse(raw.trim()).ok()?;
    let host = url.host_str()?.trim_matches(['[', ']']).to_string();
    let link_local = match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => match ip.to_ipv4() {
            Some(v4) => v4.is_link_local(),
            None => ip.is_unicast_link_local(),
        },
        Err(_) => host.trim_end_matches('.').starts_with("metadata."),
    };
    if link_local || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    emerald_fetch::check_public_url(&url)
        .is_err()
        .then_some(())?;
    Some(emerald_fetch::Origin::of(&url)?.to_string())
}

fn given<'a>(o: &'a Map<String, Value>, k: &str) -> Option<&'a Value> {
    o.get(k).filter(|v| !v.is_null())
}

fn visible(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
}

fn parse_choice(
    o: &Map<String, Value>,
    allowed: &[String],
) -> Result<(Choice, KeyChange), &'static str> {
    // "" clears a key, as null does; leaving it out keeps the stored one.
    let key = match o.get("key") {
        None => KeyChange::Keep,
        Some(Value::Null) => KeyChange::Clear,
        Some(Value::String(s)) => match auth::js_trim(s) {
            "" => KeyChange::Clear,
            k => KeyChange::Set(k.to_string()),
        },
        Some(_) => return Err("invalid_key"),
    };
    let provider = match given(o, "provider") {
        None => {
            let set = ["model", "baseUrl", "prices"]
                .iter()
                .any(|k| given(o, k).is_some());
            if set || matches!(key, KeyChange::Set(_)) {
                return Err("provider_required");
            }
            return Ok((Choice::default(), KeyChange::Clear));
        }
        Some(v) => Provider::deserialize(v).map_err(|_| "invalid_provider")?,
    };
    let text = |k: &str, e| match given(o, k) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(auth::js_trim(s))),
        Some(_) => Err(e),
    };
    let model = text("model", "invalid_model")?;
    if model.is_some_and(|m| !visible(m, 200)) {
        return Err("invalid_model");
    }
    let base_url = text("baseUrl", "invalid_base_url")?;
    let prices = match given(o, "prices") {
        None => None,
        Some(v) => {
            let known = v.as_object().is_some_and(|p| p.len() == 2);
            let p = Prices::deserialize(v).map_err(|_| "invalid_prices")?;
            let fine = |n: f64| (0.0..=1_000_000.0).contains(&n);
            if !known || !fine(p.input) || !fine(p.output) {
                return Err("invalid_prices");
            }
            Some(p)
        }
    };
    let base_url = match provider {
        Provider::Anthropic if base_url.is_some() => return Err("base_url_not_supported"),
        Provider::Anthropic if prices.is_some() => return Err("prices_not_supported"),
        Provider::Anthropic => None,
        Provider::OpenaiCompatible => {
            if model.is_none() {
                return Err("model_required");
            }
            Some(check_base_url(
                base_url.ok_or("base_url_required")?,
                allowed,
            )?)
        }
    };
    if let KeyChange::Set(k) = &key {
        let fine = match provider {
            Provider::Anthropic => stores::plausible_anthropic_key(k) && k.is_ascii(),
            Provider::OpenaiCompatible => visible(k, stores::API_KEY_MAX_LEN),
        };
        if !fine {
            return Err("invalid_key");
        }
    }
    let choice = Choice {
        provider: Some(provider),
        model: model.map(String::from),
        base_url,
        prices,
        key_ciphertext: None,
    };
    Ok((choice, key))
}

fn parse_cap(o: &Map<String, Value>) -> Result<Option<u64>, &'static str> {
    given(o, "monthlyCapCents")
        .map(|v| {
            v.as_u64()
                .filter(|c| *c <= MAX_CAP_CENTS)
                .ok_or("invalid_monthlyCapCents")
        })
        .transpose()
}

/// PUT replaces the document; a key it does not know is a mistake to report.
fn object<'a>(body: &'a Value, known: &[&str]) -> Result<&'a Map<String, Value>, &'static str> {
    let o = body.as_object().ok_or("invalid_body")?;
    if o.keys().any(|k| !known.contains(&k.as_str())) {
        return Err("unknown_key");
    }
    Ok(o)
}

/// The stored key survives only when it was entered for the same address.
fn apply_key(st: &AppState, row: &str, old: &Choice, new: &mut Choice, change: &KeyChange) {
    new.key_ciphertext = match change {
        KeyChange::Set(k) => {
            let secret = &st.config.auth.session_secret;
            Some(stores::seal_key(secret, &binding(row, new), k))
        }
        KeyChange::Keep if binding(row, old) == binding(row, new) => old.key_ciphertext.clone(),
        KeyChange::Keep | KeyChange::Clear => None,
    };
}

// --- the routes ------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/settings/ai",
            get(mine_get).put(mine_put).delete(mine_delete),
        )
        .route("/api/settings/ai/test", post(mine_test))
        .route(
            "/api/settings/ai/household",
            get(household_get).put(household_put),
        )
        .route("/api/settings/ai/household/test", post(household_test))
}

fn bad(code: &'static str) -> Response {
    err(StatusCode::BAD_REQUEST, code)
}

fn db(e: sqlx::Error) -> Response {
    auth::Error::from(e).into_response()
}

fn choice_json(c: &Choice, key: Option<&str>) -> Value {
    json!({
        "provider": c.provider,
        "model": c.model,
        "baseUrl": c.base_url,
        "prices": c.prices,
        "key": stores::key_info(key),
    })
}

async fn mine_json(st: &AppState, sub: &str) -> Result<Response, Response> {
    let pool = &st.auth.pool;
    let h: Household = load(pool, HOUSEHOLD).await.map_err(db)?;
    let m: Member = load(pool, &member_row(sub)).await.map_err(db)?;
    let key = match m.choice.provider {
        Some(Provider::OpenaiCompatible) => stored_key(st, &member_row(sub), &m.choice),
        _ => anthropic_key(st, sub).await.map_err(db)?,
    };
    let (effective, blocked) = match resolve(st, sub).await.map_err(db)? {
        Ok(r) => (
            json!({ "source": r.source, "provider": r.target.provider, "model": r.target.model }),
            over_cap(st, sub, &r, 0.0)
                .await
                .map_or(Value::Null, |d| d["reason"].clone()),
        ),
        Err(why) => (Value::Null, why.code().into()),
    };
    let mut v = choice_json(&m.choice, key.as_deref());
    v["monthlyCapCents"] = json!(m.monthly_cap_cents);
    v["enabled"] = st.config.external_ranking_enabled().into();
    v["membersMayBringOwn"] = h.members_may_bring_own.into();
    v["effective"] = effective;
    v["blocked"] = blocked;
    v["usage"] = usage_json(m.monthly_cap_cents, spent(st, sub).await.0);
    Ok(Json(v).into_response())
}

async fn mine_get(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
) -> Result<Response, Response> {
    mine_json(&st, &p.session.sub).await
}

async fn mine_put(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    let sub = &p.session.sub;
    expected_sub(&headers, sub)?;
    if !st.config.external_ranking_enabled() {
        return Err(err(StatusCode::FORBIDDEN, "external_ranking_disabled"));
    }
    let body = auth::json_body(body, BODY_LIMIT).await?;
    let known = [
        "provider",
        "model",
        "baseUrl",
        "prices",
        "key",
        "monthlyCapCents",
    ];
    let o = object(&body, &known).map_err(bad)?;
    let _writing = st.suggestions.ai_writes.lock().await;
    let pool = &st.auth.pool;
    let h: Household = load(pool, HOUSEHOLD).await.map_err(db)?;
    let old: Member = load(pool, &member_row(sub)).await.map_err(db)?;
    let (mut choice, key) = parse_choice(o, &h.allowed_local_urls).map_err(bad)?;
    let monthly_cap_cents = parse_cap(o).map_err(bad)?;
    // A cap of one's own is always allowed; a provider may not be.
    if choice.provider.is_some() && !h.members_may_bring_own {
        return Err(err(StatusCode::FORBIDDEN, "own_ai_not_allowed"));
    }
    if choice.provider == Some(Provider::Anthropic) {
        match &key {
            KeyChange::Set(k) => stores::set_api_key(pool, &st.config.auth.session_secret, sub, k)
                .await
                .map_err(db)?,
            KeyChange::Clear => drop(stores::delete_anthropic_key(pool, sub).await.map_err(db)?),
            KeyChange::Keep => {}
        }
    } else {
        apply_key(&st, &member_row(sub), &old.choice, &mut choice, &key);
    }
    let doc = Member {
        choice,
        monthly_cap_cents,
    };
    save(pool, &member_row(sub), &doc).await.map_err(db)?;
    mine_json(&st, sub).await
}

/// Forget the choice and every key of the caller's. Works even while
/// external ranking is off.
async fn mine_delete(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let sub = &p.session.sub;
    expected_sub(&headers, sub)?;
    let _writing = st.suggestions.ai_writes.lock().await;
    stores::delete_api_key(&st.auth.pool, sub)
        .await
        .map_err(db)?;
    mine_json(&st, sub).await
}

async fn household_json(st: &AppState) -> Result<Response, Response> {
    let h: Household = load(&st.auth.pool, HOUSEHOLD).await.map_err(db)?;
    let key = stored_key(st, HOUSEHOLD, &h.choice);
    let mut v = choice_json(&h.choice, key.as_deref());
    v["monthlyCapCents"] = json!(h.monthly_cap_cents);
    v["membersMayBringOwn"] = h.members_may_bring_own.into();
    v["allowedLocalUrls"] = json!(h.allowed_local_urls);
    v["serverModel"] = st.config.suggestions_model.clone().into();
    v["enabled"] = st.config.external_ranking_enabled().into();
    v["usage"] = usage_json(h.monthly_cap_cents, spent(st, "").await.1);
    Ok(Json(v).into_response())
}

async fn household_get(
    State(st): State<AppState>,
    _admin: auth::RequireAdmin,
) -> Result<Response, Response> {
    household_json(&st).await
}

async fn household_put(
    State(st): State<AppState>,
    _admin: auth::RequireAdmin,
    body: Body,
) -> Result<Response, Response> {
    let body = auth::json_body(body, BODY_LIMIT).await?;
    let known = [
        "provider",
        "model",
        "baseUrl",
        "prices",
        "key",
        "monthlyCapCents",
        "membersMayBringOwn",
        "allowedLocalUrls",
    ];
    let o = object(&body, &known).map_err(bad)?;
    let members_may_bring_own = match given(o, "membersMayBringOwn") {
        None => true,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad("invalid_membersMayBringOwn"))?,
    };
    let allowed_local_urls = match given(o, "allowedLocalUrls") {
        None => vec![],
        Some(v) => v
            .as_array()
            .filter(|a| a.len() <= MAX_LOCAL_URLS)
            .and_then(|a| a.iter().map(|u| local_origin(u.as_str()?)).collect())
            .ok_or_else(|| bad("invalid_allowedLocalUrls"))?,
    };
    let _writing = st.suggestions.ai_writes.lock().await;
    let old: Household = load(&st.auth.pool, HOUSEHOLD).await.map_err(db)?;
    let (mut choice, key) = parse_choice(o, &allowed_local_urls).map_err(bad)?;
    apply_key(&st, HOUSEHOLD, &old.choice, &mut choice, &key);
    let doc = Household {
        choice,
        members_may_bring_own,
        monthly_cap_cents: parse_cap(o).map_err(bad)?,
        allowed_local_urls,
    };
    save(&st.auth.pool, HOUSEHOLD, &doc).await.map_err(db)?;
    household_json(&st).await
}

/// One minimal call. It carries nothing about the household, counts toward
/// the caps and is logged like any other. A failed call is still a 200: the
/// test ran, and `ok` is its result.
async fn test(
    st: &AppState,
    p: &auth::Principal,
    resolved: Result<Resolved, Unavailable>,
) -> Response {
    let failed = |error: &str| Json(json!({ "ok": false, "error": error })).into_response();
    let r = match resolved {
        Ok(r) => r,
        Err(why) => return failed(why.code()),
    };
    let sub = &p.session.sub;
    if let Some(why) = over_cap(st, sub, &r, 0.0).await {
        return failed(why["reason"].as_str().unwrap_or_default());
    }
    let t = &r.target;
    let body = json!({
        "model": t.model,
        "max_tokens": 16,
        "messages": [{ "role": "user", "content": "Reply with the word OK." }],
    });
    let start = std::time::Instant::now();
    let limit = prompt::deadline(st, t);
    let sent = tokio::time::timeout(limit, provider::send(st, t, &body)).await;
    let latency = start.elapsed().as_millis() as u64;
    let sent = sent.unwrap_or_else(|_| {
        Err(prompt::ClaudeError {
            message: format!("no answer within {} s", limit.as_secs()),
            status: None,
        })
    });
    let username = &p.session.username;
    let (mut ev, reply) = match &sent {
        Ok(a) => {
            let used = prompt::usage_of(&a.message);
            let cost = t.cost_cents(&used, a.reported_cents);
            let answered = a.message["model"].as_str().unwrap_or(&t.model);
            let reply = json!({
                "ok": true,
                "provider": t.provider,
                "model": auth::js_slice(answered, 200),
                "latencyMs": latency,
            });
            let ev = usage::Event::call(
                sub,
                username,
                &t.model,
                stores::Kind::Movie,
                1,
                &used,
                cost.unwrap_or(0.0),
            );
            (ev, reply)
        }
        Err(e) => {
            let reply = json!({
                "ok": false,
                "error": "call_failed",
                "message": e.message,
                "status": e.status,
                "provider": t.provider,
                "model": t.model,
                "latencyMs": latency,
            });
            let kind = stores::Kind::Movie;
            (
                usage::Event::error(sub, username, &t.model, kind, &e.message),
                reply,
            )
        }
    };
    ev.kind = None;
    ev.provider = usage::provider_field(t.provider);
    if let Err(e) = usage::append(&st.usage, &ev).await {
        tracing::error!(event = "ai", error = %e, "usage log append failed");
    }
    Json(reply).into_response()
}

#[allow(clippy::result_large_err)]
fn may_test(st: &AppState, sub: &str) -> Result<(), Response> {
    if !st.config.external_ranking_enabled() {
        return Err(err(StatusCode::FORBIDDEN, "external_ranking_disabled"));
    }
    st.suggestions.ai_tests.0.check(sub)
}

async fn mine_test(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
) -> Result<Response, Response> {
    may_test(&st, &p.session.sub)?;
    let resolved = resolve(&st, &p.session.sub).await.map_err(db)?;
    Ok(test(&st, &p, resolved).await)
}

/// The household's choice with the household's key, never the admin's own.
async fn household_test(
    State(st): State<AppState>,
    auth::RequireAdmin(p): auth::RequireAdmin,
) -> Result<Response, Response> {
    may_test(&st, &p.session.sub)?;
    let h: Household = load(&st.auth.pool, HOUSEHOLD).await.map_err(db)?;
    let resolved = household_target(&st, &h, None).map(|target| Resolved {
        target,
        source: "household",
        member_cap: None,
        household_cap: h.monthly_cap_cents,
    });
    Ok(test(&st, &p, resolved).await)
}
