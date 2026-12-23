//! The routes of `moving`. Each exists twice with the same handler: for a
//! studio's owner on the studio's own host, and for the platform operator on
//! the platform host with the studio in the path.

use crate::api::{J, ok, spool};
use crate::auth::{Operator, Owner};
use crate::db::{Decisions, Fix, MoveKind, Pass, Scope, TenantDb};
use crate::error::{ApiError, ApiResult, json_response};
use crate::ids::is_safe_id;
use crate::moving::{self, MoveOptions, words};
use crate::state::AppState;
use crate::tenancy::HostCtx;
use axum::body::Body;
use axum::extract::{FromRequestParts, Query, RawPathParams, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};

/// The studio being moved, for a caller who may do that, and the other parts
/// of the path.
pub struct Mover {
    db: TenantDb,
    kind: Option<MoveKind>,
    item: String,
}

impl FromRequestParts<AppState> for Mover {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let on_platform = matches!(parts.extensions.get::<HostCtx>(), Some(HostCtx::Platform));
        let platform_route = parts.uri.path().starts_with("/api/platform/");
        // Who is asking comes before anything about what they ask for.
        let own = if platform_route {
            Operator::from_request_parts(parts, state).await?;
            None
        } else if on_platform {
            return Err(ApiError::NotFound);
        } else {
            Some(Owner::from_request_parts(parts, state).await?.tenant.db)
        };
        let params = RawPathParams::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError::NotFound)?;
        let get = |k: &str| params.iter().find(|(n, _)| *n == k).map(|(_, v)| v);
        for (_, v) in &params {
            if !is_safe_id(v) {
                return Err(ApiError::NotFound);
            }
        }
        let kind = match get("kind") {
            Some(k) => Some(MoveKind::parse(k).ok_or(ApiError::NotFound)?),
            None => None,
        };
        let item = get("item").unwrap_or("").to_string();
        let db = match own {
            Some(db) => db,
            None => {
                let t = state
                    .db
                    .platform()
                    .tenant_by_id(get("id").unwrap_or(""))
                    .await?
                    .ok_or(ApiError::NotFound)?;
                state.db.tenant(&t.id)
            }
        };
        Ok(Mover { db, kind, item })
    }
}

fn parsed(s: &Option<String>) -> Value {
    s.as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null)
}

/// Where the move stands.
pub async fn get(m: Mover) -> ApiResult<Response> {
    let settings = m.db.move_settings().await?;
    let current = match m.db.move_latest().await? {
        None => Value::Null,
        Some(r) => {
            let files: Vec<Value> =
                m.db.move_files(&r.id)
                    .await?
                    .iter()
                    .map(|f| json!({"name": f.name, "bytes": f.bytes}))
                    .collect();
            let mut summary = parsed(&r.summary);
            for k in ["would", "result"] {
                if summary[k].is_object() {
                    summary[k]["held_because"] = words::because(&summary[k]["held_by_reason"]);
                }
            }
            json!({
                "id": r.id, "status": r.status, "digest": r.digest, "files": files,
                "options": parsed(&Some(r.options)), "summary": summary,
                "created_at": r.created_at, "applied_at": r.applied_at,
            })
        }
    };
    Ok(ok(json!({
        "move": current,
        "decisions": settings.decisions,
        "charging_here": settings.cut_over,
        "held": m.db.move_held_counts().await?,
        "plans": m.db.list_plans(false).await?,
    })))
}

pub async fn start(State(state): State<AppState>, m: Mover) -> ApiResult<Response> {
    let id = moving::start(&state, &m.db).await?;
    Ok(json_response(
        StatusCode::CREATED,
        json!({ "id": id }).to_string(),
    ))
}

pub async fn discard(State(state): State<AppState>, m: Mover) -> ApiResult<Response> {
    moving::discard(&state, &m.db, &m.item).await?;
    Ok(ok(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct FileName {
    #[serde(default)]
    name: String,
}

/// One file of the export, or a zip of them, as the raw request body.
pub async fn upload(
    State(state): State<AppState>,
    m: Mover,
    Query(q): Query<FileName>,
    body: Body,
) -> ApiResult<Response> {
    // Before a byte is read: is there anything to upload to?
    match m.db.move_row(&m.item).await? {
        Some(r) if r.status != "applied" => {}
        Some(_) => return Err(ApiError::Conflict),
        None => return Err(ApiError::NotFound),
    }
    let (tmp, bytes) = spool(&state, body, state.cfg.max_export_bytes).await?;
    if bytes == 0 {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(ApiError::BadRequest("body"));
    }
    let n = moving::add_file(&state, &m.db, &m.item, &q.name, tmp).await?;
    Ok(ok(json!({ "files": n, "bytes": bytes })))
}

#[derive(Deserialize)]
pub struct PreviewBody {
    customers_zone: Option<String>,
    transactions_zone: Option<String>,
    #[serde(default)]
    cut_over: bool,
    /// `None`: the answers given so far.
    decisions: Option<Decisions>,
}

pub async fn preview(
    State(state): State<AppState>,
    m: Mover,
    J(b): J<PreviewBody>,
) -> ApiResult<Response> {
    let decisions = match b.decisions {
        Some(d) => d,
        None => m.db.move_settings().await?.decisions,
    };
    let opts = MoveOptions {
        customers_zone: b.customers_zone.filter(|z| !z.trim().is_empty()),
        transactions_zone: b.transactions_zone.filter(|z| !z.trim().is_empty()),
        cut_over: b.cut_over,
        decisions,
    };
    Ok(ok(moving::preview(&state, &m.db, &m.item, opts).await?))
}

#[derive(Deserialize)]
pub struct ApplyBody {
    digest: String,
    #[serde(default)]
    date_order_confirmed: bool,
    #[serde(default)]
    time_zone_confirmed: bool,
}

pub async fn apply(
    State(state): State<AppState>,
    m: Mover,
    J(b): J<ApplyBody>,
) -> ApiResult<Response> {
    // A file that mixes both orders cannot be told from one that does not:
    // only a person who knows a member's real date can.
    if !b.date_order_confirmed {
        return Err(ApiError::BadRequest("date_order_confirmed"));
    }
    if !b.time_zone_confirmed {
        return Err(ApiError::BadRequest("time_zone_confirmed"));
    }
    let r = moving::apply(&state, &m.db, &m.item, &b.digest).await?;
    Ok(ok(json!({ "result": r })))
}

/// Every repair, merge, flag and refusal of the mover.
pub async fn report(m: Mover) -> ApiResult<Response> {
    let r = m.db.move_report(&m.item).await?.ok_or(ApiError::NotFound)?;
    Ok(json_response(StatusCode::OK, r))
}

#[derive(Deserialize)]
pub struct HeldQuery {
    #[serde(default)]
    kind: String,
    /// `<kind>/<id>` of the last one seen.
    #[serde(default)]
    after: String,
}

const PAGE: i64 = 100;

pub async fn held(m: Mover, Query(q): Query<HeldQuery>) -> ApiResult<Response> {
    let kind = match q.kind.as_str() {
        "" => None,
        k => Some(MoveKind::parse(k).ok_or(ApiError::BadRequest("kind"))?),
    };
    let after = match q.after.split_once('/') {
        Some((k, id)) => Some((MoveKind::parse(k).ok_or(ApiError::BadRequest("after"))?, id)),
        None => None,
    };
    let list = m.db.move_held(kind, after, PAGE).await?;
    let next = (list.len() as i64 == PAGE)
        .then(|| list.last().map(|i| format!("{}/{}", i.kind.as_str(), i.id)))
        .flatten();
    Ok(ok(json!({
        "held": list.iter().map(words::held).collect::<Vec<_>>(),
        "next": next,
        "counts": m.db.move_held_counts().await?,
    })))
}

/// One decision about one held thing.
pub async fn resolve(
    State(state): State<AppState>,
    m: Mover,
    J(fix): J<Fix>,
) -> ApiResult<Response> {
    let kind = m.kind.ok_or(ApiError::NotFound)?;
    let owner =
        m.db.move_owner(kind, &m.item)
            .await?
            .ok_or(ApiError::NotFound)?;
    let fits = match (&fix, kind) {
        (Fix::Dismiss, _) => true,
        (Fix::Accept { .. }, k) => !matches!(k, MoveKind::Subscription | MoveKind::Plan),
        (Fix::Renew { .. }, k) => k == MoveKind::Subscription,
        (Fix::Access { .. }, k) => matches!(k, MoveKind::Subscription | MoveKind::Purchase),
    };
    if !fits {
        return Err(ApiError::BadRequest("do"));
    }
    if let Fix::Renew { at, plan_id } = &fix {
        let now = m.db.billing_clock().clock() + m.db.billing_clock_offset().await?;
        // Two years: nothing renews less often than yearly.
        if *at <= now || *at > now + 2 * 366 * 86_400 {
            return Err(ApiError::BadRequest("at"));
        }
        if let Some(p) = plan_id {
            let p = m.db.plan(p).await?.ok_or(ApiError::NotFound)?;
            crate::db::plan_spec(&p).map_err(|_| ApiError::BadRequest("plan_id"))?;
        }
    }
    if let Fix::Access { at: Some(at) } = &fix
        && !(0..=crate::db::FOREVER).contains(at)
    {
        return Err(ApiError::BadRequest("at"));
    }
    state.billing.recover(&m.db).await?;
    m.db.move_settle(Pass {
        plan: None,
        scope: owner.map_or(Scope::All, Scope::Owner),
        fix: Some((kind, &m.item, fix)),
        decisions: None,
        cut_over: false,
        mark: None,
        write: true,
    })
    .await?;
    Ok(ok(json!({ "held": m.db.move_held_counts().await? })))
}

/// Answer the questions the export leaves open, after it has been applied.
pub async fn decide(
    State(state): State<AppState>,
    m: Mover,
    J(d): J<Decisions>,
) -> ApiResult<Response> {
    d.check().map_err(ApiError::BadRequest)?;
    state.billing.recover(&m.db).await?;
    let r =
        m.db.move_settle(Pass {
            plan: None,
            scope: Scope::All,
            fix: None,
            decisions: Some(d),
            cut_over: false,
            mark: None,
            write: true,
        })
        .await?;
    Ok(ok(json!({ "result": r })))
}
