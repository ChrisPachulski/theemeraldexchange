//! Request handlers. None of them touch SQL or build a storage path by hand:
//! data goes through the caller's `TenantScope.db`, files through `MediaKey`.

use crate::auth::{
    self, Member, Operator, Owner, Staff, TenantScope, Viewer, client_addr, limit_auth, password_ok,
};
use crate::billing::{BillingFail, What, views};
use crate::branding;
use crate::db::{
    BrandingPatch, Collection, CollectionPatch, ImportDoc, Link, Role, TenantDb, User, Video,
    VideoPatch, Want, normalize_email, plan_spec,
};
use crate::entitlements::Decision;
use crate::error::{ApiError, ApiResult, json_response};
use crate::ids::{is_safe_id, now};
use crate::media::store::{HlsPath, MediaKey};
use crate::media::token::{self, PlaybackClaims, hash_token};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

// ------------------------------------------------------------ extractors

/// A JSON body. Errors never describe what was wrong with the input.
pub struct J<T>(pub T);

const JSON_LIMIT: usize = 1024 * 1024;
const IMPORT_LIMIT: usize = 64 * 1024 * 1024;

async fn read_json<T: DeserializeOwned>(req: Request, limit: usize) -> Result<T, ApiError> {
    let is_json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim_start()
                .to_ascii_lowercase()
                .starts_with("application/json")
        });
    if !is_json {
        return Err(ApiError::BadRequest("content_type"));
    }
    let bytes = axum::body::to_bytes(req.into_body(), limit)
        .await
        .map_err(|_| ApiError::TooLarge)?;
    serde_json::from_slice(&bytes).map_err(|_| ApiError::BadRequest("body"))
}

impl<T: DeserializeOwned> FromRequest<AppState> for J<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, _: &AppState) -> Result<Self, ApiError> {
        read_json(req, JSON_LIMIT).await.map(J)
    }
}

/// The (much larger) import document.
pub struct ImportBody(pub ImportDoc);

impl FromRequest<AppState> for ImportBody {
    type Rejection = ApiError;
    async fn from_request(req: Request, _: &AppState) -> Result<Self, ApiError> {
        read_json(req, IMPORT_LIMIT).await.map(ImportBody)
    }
}

/// One path id. Anything that is not the shape of our ids is a 404 before it
/// reaches the database or the store.
pub struct Id(pub String);

impl FromRequestParts<AppState> for Id {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let Path(id) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError::NotFound)?;
        if !is_safe_id(&id) {
            return Err(ApiError::NotFound);
        }
        Ok(Id(id))
    }
}

pub struct Id2(pub String, pub String);

impl FromRequestParts<AppState> for Id2 {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let Path((a, b)) = Path::<(String, String)>::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError::NotFound)?;
        if !is_safe_id(&a) || !is_safe_id(&b) {
            return Err(ApiError::NotFound);
        }
        Ok(Id2(a, b))
    }
}

pub fn ok(v: Value) -> Response {
    json_response(StatusCode::OK, v.to_string())
}

// ---------------------------------------------------------------- system

pub async fn healthz(State(state): State<AppState>) -> Response {
    if state.db.platform().ping().await {
        ok(json!({ "ok": true }))
    } else {
        ApiError::Unavailable.into_response()
    }
}

pub async fn version() -> Response {
    ok(json!({
        "name": "emerald-studio",
        "version": env!("CARGO_PKG_VERSION"),
        "commit": option_env!("STUDIO_GIT_SHA").unwrap_or("dev"),
    }))
}

// ------------------------------------------------------------ public views

fn user_json(u: &User) -> Value {
    json!({ "id": u.id, "email": u.email, "name": u.name, "role": u.role.as_str() })
}

/// What a viewer may know about a title. No storage size, no draft state.
fn public_video(v: &Video) -> Value {
    json!({
        "id": v.id,
        "title": v.title,
        "description": v.description,
        "free": v.is_free(),
        "duration_secs": v.duration_secs,
        "has_thumb": v.has_thumb,
        "tags": v.tags,
    })
}

async fn branding_json(tenant: &TenantScope) -> ApiResult<Value> {
    let b = tenant.db.branding().await?;
    let mut v = serde_json::to_value(&b).map_err(|_| ApiError::Internal)?;
    v["has_logo"] = json!(b.logo_mime.is_some());
    v["fonts"] = json!(
        branding::SAFE_FONTS
            .iter()
            .map(|(k, _)| *k)
            .collect::<Vec<_>>()
    );
    Ok(v)
}

pub async fn get_branding(tenant: TenantScope) -> ApiResult<Response> {
    Ok(ok(branding_json(&tenant).await?))
}

pub async fn theme_css(tenant: TenantScope) -> ApiResult<Response> {
    let css = branding::theme_css(&tenant.db.branding().await?);
    Ok(([(header::CONTENT_TYPE, "text/css; charset=utf-8")], css).into_response())
}

async fn serve_object(
    state: &AppState,
    key: &MediaKey,
    content_type: &'static str,
) -> ApiResult<Response> {
    let Some(obj) = state.store.open(key, None).await? else {
        return Err(ApiError::NotFound);
    };
    let mut res = Response::new(Body::from_stream(tokio_util::io::ReaderStream::new(
        obj.reader,
    )));
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(obj.len));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    Ok(res)
}

fn image_type(mime: &str) -> &'static str {
    match mime {
        "image/png" => "image/png",
        "image/webp" => "image/webp",
        _ => "image/jpeg",
    }
}

pub async fn logo(State(state): State<AppState>, tenant: TenantScope) -> ApiResult<Response> {
    let b = tenant.db.branding().await?;
    let mime = b.logo_mime.ok_or(ApiError::NotFound)?;
    let key = MediaKey::logo(&tenant.id).ok_or(ApiError::NotFound)?;
    serve_object(&state, &key, image_type(&mime)).await
}

pub async fn session(v: Viewer) -> Response {
    match &v.auth {
        Some(a) => ok(json!({ "user": user_json(&a.user), "csrf": a.csrf_token })),
        None => ok(json!({ "user": null, "csrf": null })),
    }
}

/// May this caller browse the catalogue? Public tenants: anyone. Otherwise
/// members only.
async fn require_catalogue(v: &Viewer) -> ApiResult<()> {
    if v.auth.is_some() {
        return Ok(());
    }
    if v.tenant.db.branding().await?.catalogue_visibility == "public" {
        Ok(())
    } else {
        Err(ApiError::Unauthorized)
    }
}

#[derive(Deserialize, Default)]
pub struct CatalogueQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    tag: String,
}

pub async fn catalogue(
    State(state): State<AppState>,
    v: Viewer,
    q: Result<Query<CatalogueQuery>, axum::extract::rejection::QueryRejection>,
) -> ApiResult<Response> {
    require_catalogue(&v).await?;
    let q = q.map(|q| q.0).unwrap_or_default();
    let at = now();
    let videos = v.tenant.db.list_live_videos(at, &q.q, &q.tag).await?;
    // Collections list only titles that are live right now.
    let all_live: std::collections::HashSet<String> = if q.q.is_empty() && q.tag.is_empty() {
        videos.iter().map(|x| x.id.clone()).collect()
    } else {
        v.tenant
            .db
            .list_live_videos(at, "", "")
            .await?
            .into_iter()
            .map(|x| x.id)
            .collect()
    };
    let collections: Vec<Value> = v
        .tenant
        .db
        .list_collections(true)
        .await?
        .into_iter()
        .map(|c| public_collection(&c, &all_live))
        .collect();
    let currency = v.tenant.db.billing_currency().await?;
    let plans: Vec<Value> = v
        .tenant
        .db
        .list_plans(true)
        .await?
        .iter()
        .map(|p| {
            let mut out = json!(p);
            out["for_sale"] = json!(
                state.billing.payments().is_some()
                    && plan_spec(p).is_ok_and(|s| s.currency == currency)
            );
            out
        })
        .collect();
    Ok(ok(json!({
        "videos": videos.iter().map(public_video).collect::<Vec<_>>(),
        "collections": collections,
        "plans": plans,
    })))
}

fn public_collection(c: &Collection, live: &std::collections::HashSet<String>) -> Value {
    json!({
        "id": c.id,
        "title": c.title,
        "description": c.description,
        "kind": c.kind,
        "video_ids": c.video_ids.iter().filter(|id| live.contains(*id)).collect::<Vec<_>>(),
    })
}

pub async fn get_video(
    State(state): State<AppState>,
    v: Viewer,
    Id(id): Id,
) -> ApiResult<Response> {
    require_catalogue(&v).await?;
    let at = now();
    let video = v
        .tenant
        .db
        .live_video(&id, at)
        .await?
        .ok_or(ApiError::NotFound)?;
    let decision = state
        .entitlements
        .can_watch(&v.tenant.db, v.user(), &video, at)
        .await?;
    let resume = match v.user() {
        Some(u) => v.tenant.db.progress(&u.id, &video.id).await?,
        None => 0,
    };
    let mut out = public_video(&video);
    out["can_watch"] = json!(decision.allowed());
    out["needs_sign_in"] = json!(decision == Decision::DenySignIn);
    out["resume_at"] = json!(resume);
    out["offers"] = if video.is_free() {
        json!([])
    } else {
        json!(v.tenant.db.offers_for(&video.id).await?)
    };
    Ok(ok(out))
}

pub async fn thumb(State(state): State<AppState>, v: Viewer, Id(id): Id) -> ApiResult<Response> {
    let staff = v.user().is_some_and(|u| u.role.is_staff());
    let video = if staff {
        v.tenant.db.video(&id).await?
    } else {
        require_catalogue(&v)
            .await
            .map_err(|_| ApiError::NotFound)?;
        v.tenant.db.live_video(&id, now()).await?
    };
    let video = video.filter(|x| x.has_thumb).ok_or(ApiError::NotFound)?;
    let key = MediaKey::thumb(&v.tenant.id, &video.id).ok_or(ApiError::NotFound)?;
    serve_object(&state, &key, "image/jpeg").await
}

// ------------------------------------------------------------------- auth

#[derive(Deserialize)]
pub struct SignupBody {
    email: String,
    password: String,
    #[serde(default)]
    name: String,
}

/// Always answers the same way, whether or not the address already had an
/// account here, and does the same (expensive) hashing work either way.
pub async fn signup(
    State(state): State<AppState>,
    tenant: TenantScope,
    parts: Parts,
    J(b): J<SignupBody>,
) -> ApiResult<Response> {
    limit_auth(&state, &tenant.id, &client_addr(&state, &parts), &b.email)?;
    if tenant.db.branding().await?.signup_mode != "open" {
        return Err(ApiError::Forbidden);
    }
    if normalize_email(&b.email).is_none() {
        return Err(ApiError::BadRequest("email"));
    }
    if !password_ok(&b.password) {
        return Err(ApiError::BadRequest("password"));
    }
    let hash = state.hasher.hash(&b.password).await;
    match tenant
        .db
        .create_user(&b.email, &b.name, Role::Member, Some(&hash))
        .await
    {
        Ok(_) | Err(crate::db::DbError::Conflict) => Ok(ok(json!({ "ok": true }))),
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
pub struct LoginBody {
    email: String,
    password: String,
}

fn invalid_credentials() -> Response {
    json_response(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "invalid_credentials" }).to_string(),
    )
}

pub async fn login(
    State(state): State<AppState>,
    tenant: TenantScope,
    parts: Parts,
    J(b): J<LoginBody>,
) -> ApiResult<Response> {
    limit_auth(&state, &tenant.id, &client_addr(&state, &parts), &b.email)?;
    let user = tenant
        .db
        .user_by_email(&b.email)
        .await?
        .filter(|u| u.active);
    let hash = user.as_ref().and_then(|u| u.password_hash.clone());
    let pw: String = b.password.chars().take(auth::MAX_PASSWORD_LEN).collect();
    if !state.hasher.verify(&pw, hash).await {
        return Ok(invalid_credentials());
    }
    let user = user.ok_or(ApiError::Internal)?;
    let (cookie, csrf) = auth::start_session(&state, &tenant, &user.id).await?;
    let mut res = ok(json!({ "user": user_json(&user), "csrf": csrf }));
    res.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(|_| ApiError::Internal)?,
    );
    Ok(res)
}

pub async fn logout(State(state): State<AppState>, m: Member) -> ApiResult<Response> {
    m.tenant.db.delete_session(&m.auth.token_hash).await?;
    let mut res = ok(json!({ "ok": true }));
    res.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&auth::session_cookie(&state, "", 0))
            .map_err(|_| ApiError::Internal)?,
    );
    Ok(res)
}

#[derive(Deserialize)]
pub struct ClaimBody {
    token: String,
    password: String,
}

/// Set a password with a one-time link (imported or staff-created accounts).
pub async fn claim(
    State(state): State<AppState>,
    tenant: TenantScope,
    parts: Parts,
    J(b): J<ClaimBody>,
) -> ApiResult<Response> {
    limit_auth(&state, &tenant.id, &client_addr(&state, &parts), "")?;
    if !password_ok(&b.password) {
        return Err(ApiError::BadRequest("password"));
    }
    let hash = state.hasher.hash(&b.password).await;
    let token: String = b.token.chars().take(128).collect();
    let Some(user_id) = tenant
        .db
        .consume_claim(&hash_token(&tenant.id, &token))
        .await?
    else {
        return Err(ApiError::BadRequest("token"));
    };
    tenant.db.set_password_hash(&user_id, &hash).await?;
    tenant.db.delete_user_sessions(&user_id).await?;
    Ok(ok(json!({ "ok": true })))
}

// ---------------------------------------------------------------- account

pub async fn account(m: Member) -> ApiResult<Response> {
    let at = now();
    let subs = m.tenant.db.subscriptions_for(&m.auth.user.id).await?;
    let plans = m.tenant.db.list_plans(false).await?;
    // Billed subscriptions are in /api/billing.
    let subs: Vec<Value> = subs
        .iter()
        .filter(|s| !s.billed)
        .map(|s| {
            json!({
                "plan": plans.iter().find(|p| p.id == s.plan_id).map(|p| p.name.clone()),
                "status": s.status,
                "next_renewal_at": s.next_renewal_at,
            })
        })
        .collect();
    let rentals: Vec<Value> = m
        .tenant
        .db
        .rentals_for(&m.auth.user.id, at)
        .await?
        .into_iter()
        .map(|(video_id, until)| json!({ "video_id": video_id, "until": until }))
        .collect();
    Ok(ok(json!({
        "user": user_json(&m.auth.user),
        "subscriptions": subs,
        "has_active_subscription": m.tenant.db.has_granted_subscription(&m.auth.user.id, at).await?,
        "rentals": rentals,
    })))
}

#[derive(Deserialize)]
pub struct PasswordBody {
    current: String,
    new: String,
}

pub async fn change_password(
    State(state): State<AppState>,
    m: Member,
    J(b): J<PasswordBody>,
) -> ApiResult<Response> {
    state
        .limiter
        .hit(&format!("{}|pw|{}", m.tenant.id, m.auth.user.id))
        .map_err(ApiError::TooMany)?;
    if !password_ok(&b.new) {
        return Err(ApiError::BadRequest("new"));
    }
    if !state
        .hasher
        .verify(&b.current, m.auth.user.password_hash.clone())
        .await
    {
        return Err(ApiError::BadRequest("current"));
    }
    let hash = state.hasher.hash(&b.new).await;
    m.tenant
        .db
        .set_password_hash(&m.auth.user.id, &hash)
        .await?;
    // Every existing session ends (a stolen cookie dies with the old
    // password); this browser gets a fresh one.
    m.tenant.db.delete_user_sessions(&m.auth.user.id).await?;
    let (cookie, csrf) = auth::start_session(&state, &m.tenant, &m.auth.user.id).await?;
    let mut res = ok(json!({ "ok": true, "csrf": csrf }));
    res.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(|_| ApiError::Internal)?,
    );
    Ok(res)
}

// --------------------------------------------------------------- playback

fn grant_ttl(duration_secs: i64) -> i64 {
    (duration_secs + 3600).clamp(3600, 12 * 3600)
}

/// Check the caller may watch, then hand back a signed manifest URL. The
/// token is in the URL path so every relative URI inside the playlists (the
/// variant playlists, init segments and media segments) carries it too.
pub async fn play(State(state): State<AppState>, v: Viewer, Id(id): Id) -> ApiResult<Response> {
    let at = now();
    require_catalogue(&v).await?;
    let video = v
        .tenant
        .db
        .live_video(&id, at)
        .await?
        .ok_or(ApiError::NotFound)?;
    match state
        .entitlements
        .can_watch(&v.tenant.db, v.user(), &video, at)
        .await?
    {
        d if d.allowed() => {}
        Decision::DenySignIn => return Err(ApiError::Unauthorized),
        _ => return Err(ApiError::PaymentRequired),
    }
    let expires_at = at + grant_ttl(video.duration_secs);
    let claims = PlaybackClaims {
        video_id: video.id.clone(),
        member: v
            .user()
            .map(|u| u.id.clone())
            .unwrap_or_else(|| "anon".into()),
        expires_at,
    };
    let token = token::sign(&state.secret, &v.tenant.id, &claims);
    v.tenant.db.add_usage(0, 0, 1).await?;
    let resume = match v.user() {
        Some(u) => v.tenant.db.progress(&u.id, &video.id).await?,
        None => 0,
    };
    Ok(ok(json!({
        "manifest_url": format!("/media/hls/{token}/master.m3u8"),
        "expires_at": expires_at,
        "resume_at": resume,
    })))
}

fn parse_range(headers: &HeaderMap) -> Option<(u64, Option<u64>)> {
    let v = headers.get(header::RANGE)?.to_str().ok()?;
    let (a, b) = v.strip_prefix("bytes=")?.split_once('-')?;
    let start = a.trim().parse().ok()?;
    let end = if b.trim().is_empty() {
        None
    } else {
        Some(b.trim().parse().ok()?)
    };
    Some((start, end))
}

/// Serve one file of a packaged video. No database access: the signed token
/// names the tenant, the video and the expiry; the file name must be on the
/// HLS allow-list. Every failure is the same 404.
pub async fn media_hls(
    State(state): State<AppState>,
    tenant: TenantScope,
    path: Result<Path<(String, String)>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let Path((tok, file)) = path.map_err(|_| ApiError::NotFound)?;
    let claims = token::verify(&state.secret, &tenant.id, &tok, now()).ok_or(ApiError::NotFound)?;
    let hls = HlsPath::parse(&file).ok_or(ApiError::NotFound)?;
    let key = MediaKey::hls(&tenant.id, &claims.video_id, &hls).ok_or(ApiError::NotFound)?;
    let range = parse_range(&headers);
    let obj = state
        .store
        .open(&key, range)
        .await?
        .ok_or(ApiError::NotFound)?;
    state.usage.add_bandwidth(&tenant.id, obj.len);
    let (total, len) = (obj.total_len, obj.len);
    let mut res = Response::new(Body::from_stream(tokio_util::io::ReaderStream::new(
        obj.reader,
    )));
    if let Some((start, _)) = range {
        if len == 0 {
            return Ok(StatusCode::RANGE_NOT_SATISFIABLE.into_response());
        }
        *res.status_mut() = StatusCode::PARTIAL_CONTENT;
        let value = format!("bytes {}-{}/{}", start, start + len - 1, total);
        res.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&value).map_err(|_| ApiError::Internal)?,
        );
    }
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(hls.content_type()),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if hls.is_playlist() {
            "private, max-age=60"
        } else {
            "private, max-age=3600"
        }),
    );
    Ok(res)
}

#[derive(Deserialize)]
pub struct ProgressBody {
    position_secs: i64,
}

/// The player reports its position every few seconds while playing. Watch
/// time is the wall-clock gap between reports, capped, so a client cannot
/// inflate (or be billed for) more than real time.
pub async fn progress(
    State(state): State<AppState>,
    m: Member,
    Id(id): Id,
    J(b): J<ProgressBody>,
) -> ApiResult<Response> {
    let at = now();
    let video = m
        .tenant
        .db
        .live_video(&id, at)
        .await?
        .ok_or(ApiError::NotFound)?;
    if !state
        .entitlements
        .can_watch(&m.tenant.db, Some(&m.auth.user), &video, at)
        .await?
        .allowed()
    {
        return Err(ApiError::PaymentRequired);
    }
    let position = b.position_secs.clamp(0, video.duration_secs.max(0));
    let gap = m
        .tenant
        .db
        .save_progress(&m.auth.user.id, &video.id, position)
        .await?;
    let watched = if gap <= 60 { gap } else { 0 };
    if watched > 0 {
        m.tenant.db.add_usage(0, watched, 0).await?;
    }
    Ok(ok(json!({ "ok": true })))
}

// ------------------------------------------------------- admin: catalogue

pub async fn admin_list_videos(s: Staff) -> ApiResult<Response> {
    Ok(ok(json!({ "videos": s.tenant.db.list_videos().await? })))
}

#[derive(Deserialize)]
pub struct NewVideo {
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    free: bool,
    #[serde(default)]
    tags: Vec<String>,
}

pub async fn admin_create_video(s: Staff, J(b): J<NewVideo>) -> ApiResult<Response> {
    let v = s
        .tenant
        .db
        .create_video(&b.title, &b.description, b.free)
        .await?;
    s.tenant.db.set_tags(&v.id, &b.tags).await?;
    let v = s.tenant.db.video(&v.id).await?.ok_or(ApiError::NotFound)?;
    Ok(json_response(StatusCode::CREATED, json!(v).to_string()))
}

pub async fn admin_get_video(s: Staff, Id(id): Id) -> ApiResult<Response> {
    let v = s.tenant.db.video(&id).await?.ok_or(ApiError::NotFound)?;
    Ok(ok(json!(v)))
}

pub async fn admin_update_video(s: Staff, Id(id): Id, J(p): J<VideoPatch>) -> ApiResult<Response> {
    let v = s
        .tenant
        .db
        .update_video(&id, &p)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(ok(json!(v)))
}

pub async fn admin_delete_video(
    State(state): State<AppState>,
    s: Staff,
    Id(id): Id,
) -> ApiResult<Response> {
    let v = s.tenant.db.video(&id).await?.ok_or(ApiError::NotFound)?;
    s.tenant.db.delete_video(&v.id).await?;
    if let Some(prefix) = MediaKey::video_prefix(&s.tenant.id, &v.id) {
        state.store.delete_prefix(&prefix).await?;
    }
    Ok(ok(json!({ "ok": true })))
}

/// Stream a request body to a temp file, refusing anything over `max`.
pub(crate) async fn spool(
    state: &AppState,
    body: Body,
    max: u64,
) -> ApiResult<(std::path::PathBuf, u64)> {
    let path = state
        .work_dir
        .join(format!("upload-{}", crate::ids::new_id("tmp")));
    let mut file = tokio::fs::File::create(&path).await?;
    let mut stream = body.into_data_stream();
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(ApiError::BadRequest("body"));
        };
        total += chunk.len() as u64;
        if total > max {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(ApiError::TooLarge);
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok((path, total))
}

/// Upload the source file (raw request body) and queue the one-time
/// conversion. The storage key comes from the tenant and the video row,
/// never from the request.
pub async fn admin_upload_source(
    State(state): State<AppState>,
    s: Staff,
    Id(id): Id,
    body: Body,
) -> ApiResult<Response> {
    let v = s.tenant.db.video(&id).await?.ok_or(ApiError::NotFound)?;
    let (tmp, bytes) = spool(&state, body, state.cfg.max_upload_bytes).await?;
    if bytes == 0 {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(ApiError::BadRequest("body"));
    }
    let job = crate::media::jobs::ingest_source(&state, &s.tenant.id, &v.id, &tmp).await?;
    Ok(json_response(
        StatusCode::ACCEPTED,
        json!({ "job_id": job, "bytes": bytes, "media_status": "queued" }).to_string(),
    ))
}

pub async fn admin_upload_thumb(
    State(state): State<AppState>,
    s: Staff,
    Id(id): Id,
    body: Body,
) -> ApiResult<Response> {
    let v = s.tenant.db.video(&id).await?.ok_or(ApiError::NotFound)?;
    let bytes = axum::body::to_bytes(body, 2 * 1024 * 1024)
        .await
        .map_err(|_| ApiError::TooLarge)?;
    if branding::sniff_image(&bytes) != Some("image/jpeg") {
        return Err(ApiError::BadRequest("image"));
    }
    let key = MediaKey::thumb(&s.tenant.id, &v.id).ok_or(ApiError::NotFound)?;
    state.store.put_bytes(&key, &bytes).await?;
    s.tenant.db.set_has_thumb(&v.id).await?;
    Ok(ok(json!({ "ok": true })))
}

pub async fn admin_jobs(s: Staff) -> ApiResult<Response> {
    Ok(ok(json!({ "jobs": s.tenant.db.list_jobs().await? })))
}

pub async fn admin_list_collections(s: Staff) -> ApiResult<Response> {
    Ok(ok(
        json!({ "collections": s.tenant.db.list_collections(false).await? }),
    ))
}

#[derive(Deserialize)]
pub struct NewCollection {
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    kind: Option<String>,
}

pub async fn admin_create_collection(s: Staff, J(b): J<NewCollection>) -> ApiResult<Response> {
    let c = s
        .tenant
        .db
        .create_collection(
            &b.title,
            &b.description,
            b.kind.as_deref().unwrap_or("collection"),
        )
        .await?;
    Ok(json_response(StatusCode::CREATED, json!(c).to_string()))
}

pub async fn admin_update_collection(
    s: Staff,
    Id(id): Id,
    J(p): J<CollectionPatch>,
) -> ApiResult<Response> {
    let c = s
        .tenant
        .db
        .update_collection(&id, &p)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(ok(json!(c)))
}

pub async fn admin_delete_collection(s: Staff, Id(id): Id) -> ApiResult<Response> {
    if !s.tenant.db.delete_collection(&id).await? {
        return Err(ApiError::NotFound);
    }
    Ok(ok(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct ItemsBody {
    video_ids: Vec<String>,
}

pub async fn admin_set_collection_items(
    s: Staff,
    Id(id): Id,
    J(b): J<ItemsBody>,
) -> ApiResult<Response> {
    let c = s
        .tenant
        .db
        .set_collection_items(&id, &b.video_ids)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(ok(json!(c)))
}

// --------------------------------------------------------- admin: members

pub async fn admin_list_members(s: Staff) -> ApiResult<Response> {
    let at = now();
    let subs = s.tenant.db.list_subscriptions().await?;
    let users = s.tenant.db.list_users().await?;
    let billing: std::collections::HashMap<String, &'static str> = s
        .tenant
        .db
        .billing_members()
        .await?
        .into_iter()
        .filter_map(|m| Some((m.user_id.clone(), views::state_from(&m)?)))
        .collect();
    let members: Vec<Value> = users
        .iter()
        .map(|u| {
            let state = billing.get(&u.id).copied();
            let granted = subs.iter().any(|x| {
                x.user_id == u.id
                    && !x.billed
                    && x.status == "active"
                    && x.next_renewal_at.is_none_or(|t| t > at)
            });
            json!({
                "id": u.id, "email": u.email, "name": u.name, "role": u.role.as_str(),
                "active": u.active, "has_password": u.has_password, "subscribed": granted || matches!(state, Some("active" | "trial" | "ending")),
                "granted": granted, "billing": state,
                "created_at": u.created_at,
            })
        })
        .collect();
    Ok(ok(json!({ "members": members })))
}

#[derive(Deserialize)]
pub struct NewMember {
    email: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    role: Option<String>,
}

/// Create an account without a password and return its one-time set-password
/// link. Staff accounts can only be created by the owner.
pub async fn admin_create_member(s: Staff, J(b): J<NewMember>) -> ApiResult<Response> {
    let role = match b.role.as_deref() {
        None | Some("member") => Role::Member,
        Some("staff") if s.auth.user.role == Role::Owner => Role::Staff,
        Some("staff") => return Err(ApiError::Forbidden),
        _ => return Err(ApiError::BadRequest("role")),
    };
    let u = s
        .tenant
        .db
        .create_user(&b.email, &b.name, role, None)
        .await?;
    let token = auth::new_claim_token(&s.tenant.id, &s.tenant.db, &u.id).await?;
    Ok(json_response(
        StatusCode::CREATED,
        json!({ "user": user_json(&u), "claim_path": format!("/#/claim/{token}") }).to_string(),
    ))
}

/// The member a staff call may act on: staff may manage members; only the
/// owner may manage staff; nobody manages the owner or themselves here.
async fn manageable(s: &Staff, id: &str) -> ApiResult<User> {
    let target = s.tenant.db.user(id).await?.ok_or(ApiError::NotFound)?;
    let allowed = match target.role {
        Role::Member => true,
        Role::Staff => s.auth.user.role == Role::Owner,
        Role::Owner => false,
    };
    if !allowed || target.id == s.auth.user.id {
        return Err(ApiError::Forbidden);
    }
    Ok(target)
}

#[derive(Deserialize)]
pub struct MemberPatch {
    active: bool,
}

/// An account that is switched off must not go on being charged. The paid
/// period is left to run out; an unpaid one ends now, so that no retry
/// collects it.
async fn stop_billing(state: &AppState, s: &Staff, user_id: &str) -> ApiResult<()> {
    let w = views::load(&s.tenant.db, user_id).await?;
    let sub = w
        .member(user_id)
        .and_then(|m| w.engine.latest_subscription(m))
        .filter(|x| x.is_live());
    let Some(sub) = sub else { return Ok(()) };
    let now = sub.open_invoice.is_some();
    if sub.cancel_at_period_end && !now {
        return Ok(());
    }
    let what = What::Cancel {
        user: user_id.to_string(),
        now,
    };
    let key = crate::ids::new_id("disable");
    match state.billing.run(&s.tenant.db, &key, what).await {
        // It ended by itself in between.
        Ok(_) | Err(BillingFail::Engine(_)) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub async fn admin_update_member(
    State(state): State<AppState>,
    s: Staff,
    Id(id): Id,
    J(b): J<MemberPatch>,
) -> ApiResult<Response> {
    let target = manageable(&s, &id).await?;
    if !b.active {
        stop_billing(&state, &s, &target.id).await?;
    }
    s.tenant.db.set_user_active(&target.id, b.active).await?;
    Ok(ok(json!({ "ok": true })))
}

pub async fn admin_member_claim_link(s: Staff, Id(id): Id) -> ApiResult<Response> {
    let target = manageable(&s, &id).await?;
    let token = auth::new_claim_token(&s.tenant.id, &s.tenant.db, &target.id).await?;
    Ok(ok(json!({ "claim_path": format!("/#/claim/{token}") })))
}

#[derive(Deserialize)]
pub struct SubscriptionBody {
    plan_id: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    next_renewal_at: Option<i64>,
}

pub async fn admin_set_subscription(
    s: Staff,
    Id(id): Id,
    J(b): J<SubscriptionBody>,
) -> ApiResult<Response> {
    let sub = s
        .tenant
        .db
        .set_subscription(
            &id,
            &b.plan_id,
            b.status.as_deref().unwrap_or("active"),
            b.next_renewal_at,
        )
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(ok(json!(sub)))
}

#[derive(Deserialize)]
pub struct RentalBody {
    until: i64,
}

pub async fn admin_grant_rental(
    s: Staff,
    Id2(user_id, video_id): Id2,
    J(b): J<RentalBody>,
) -> ApiResult<Response> {
    if !s
        .tenant
        .db
        .grant_rental(&user_id, &video_id, b.until)
        .await?
    {
        return Err(ApiError::NotFound);
    }
    Ok(ok(json!({ "ok": true })))
}

pub async fn admin_list_plans(s: Staff) -> ApiResult<Response> {
    Ok(ok(json!({ "plans": s.tenant.db.list_plans(false).await? })))
}

#[derive(Deserialize)]
pub struct NewPlan {
    name: String,
    #[serde(default)]
    price_cents: i64,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    interval: Option<String>,
    #[serde(default)]
    trial_days: i64,
}

pub async fn admin_create_plan(s: Staff, J(b): J<NewPlan>) -> ApiResult<Response> {
    let bills_in = s.tenant.db.billing_currency().await?.code();
    let currency = b.currency.as_deref().unwrap_or(bills_in);
    plan_terms(b.price_cents, b.trial_days, currency)?;
    let p = s
        .tenant
        .db
        .create_plan(
            &b.name,
            b.price_cents,
            currency,
            b.interval.as_deref().unwrap_or("month"),
        )
        .await?;
    s.tenant
        .db
        .set_plan_terms(&p.id, b.price_cents, b.trial_days)
        .await?;
    let p = s.tenant.db.plan(&p.id).await?.ok_or(ApiError::NotFound)?;
    Ok(json_response(StatusCode::CREATED, json!(p).to_string()))
}

#[derive(Deserialize)]
pub struct PlanPatch {
    #[serde(default)]
    active: Option<bool>,
    #[serde(default)]
    price_cents: Option<i64>,
    /// Members already on the plan pay the new price from their next renewal.
    /// Default: they keep the price they signed up at.
    #[serde(default)]
    existing_members: bool,
    #[serde(default)]
    trial_days: Option<i64>,
}

fn plan_terms(price: i64, trial_days: i64, currency: &str) -> ApiResult<()> {
    let min = studio_billing::Currency::from_code(currency).map_or(1, |c| c.minimum_charge());
    if price != 0 && !(min..=100_000_000).contains(&price) {
        return Err(ApiError::BadRequest("price_cents"));
    }
    if !(0..=365).contains(&trial_days) {
        return Err(ApiError::BadRequest("trial_days"));
    }
    Ok(())
}

pub async fn admin_update_plan(
    State(state): State<AppState>,
    s: Staff,
    Id(id): Id,
    J(b): J<PlanPatch>,
) -> ApiResult<Response> {
    let db = &s.tenant.db;
    let mut plan = db.plan(&id).await?.ok_or(ApiError::NotFound)?;
    if b.price_cents.is_some() || b.trial_days.is_some() {
        if b.price_cents == Some(0) && plan.price_cents > 0 {
            // Members may be paying it. Withdraw the plan instead.
            return Err(ApiError::BadRequest("price_cents"));
        }
        plan.price_cents = b.price_cents.unwrap_or(plan.price_cents);
        plan.trial_days = b.trial_days.unwrap_or(plan.trial_days);
        plan_terms(plan.price_cents, plan.trial_days, &plan.currency)?;
        // The engine first: if it refuses, the shown price must not change.
        // (If only the row fails to change, the next sale puts it right.)
        if let Ok(spec) = plan_spec(&plan) {
            state
                .billing
                .edit(db, &Want::default(), |w| {
                    if w.link(Link::Plan, &spec.id).is_some() {
                        w.price_plan(&spec, b.existing_members)?;
                    }
                    Ok(())
                })
                .await?;
        }
        db.set_plan_terms(&id, plan.price_cents, plan.trial_days)
            .await?;
    }
    if let Some(active) = b.active {
        db.set_plan_active(&id, active).await?;
    }
    Ok(ok(json!(db.plan(&id).await?.ok_or(ApiError::NotFound)?)))
}

// ------------------------------------------------- admin: look, usage, import

pub async fn admin_get_branding(s: Staff) -> ApiResult<Response> {
    Ok(ok(branding_json(&s.tenant).await?))
}

pub async fn admin_update_branding(o: Owner, J(p): J<BrandingPatch>) -> ApiResult<Response> {
    let next = branding::apply_patch(o.tenant.db.branding().await?, &p)?;
    o.tenant.db.update_branding(&next).await?;
    Ok(ok(branding_json(&o.tenant).await?))
}

pub async fn admin_upload_logo(
    State(state): State<AppState>,
    o: Owner,
    body: Body,
) -> ApiResult<Response> {
    let bytes = axum::body::to_bytes(body, 512 * 1024)
        .await
        .map_err(|_| ApiError::TooLarge)?;
    let mime = branding::sniff_image(&bytes).ok_or(ApiError::BadRequest("image"))?;
    let key = MediaKey::logo(&o.tenant.id).ok_or(ApiError::Internal)?;
    state.store.put_bytes(&key, &bytes).await?;
    o.tenant.db.set_logo_mime(Some(mime)).await?;
    Ok(ok(json!({ "ok": true })))
}

pub async fn admin_usage(State(state): State<AppState>, s: Staff) -> ApiResult<Response> {
    state.flush_usage().await;
    Ok(ok(json!(s.tenant.db.usage().await?)))
}

/// Import a mover document into the CALLER's tenant. The tenant comes from
/// the host and session; a `tenant_id` in the body is not a field and is
/// ignored.
pub async fn admin_import(
    State(state): State<AppState>,
    o: Owner,
    ImportBody(doc): ImportBody,
) -> ApiResult<Response> {
    import_into(&state, &o.tenant.db, &doc).await
}

async fn import_into(state: &AppState, db: &TenantDb, doc: &ImportDoc) -> ApiResult<Response> {
    // An interrupted billing command has to be finished before billing data
    // changes; the import itself refuses to run over one.
    state.billing.recover(db).await?;
    Ok(ok(json!(db.import(doc).await?)))
}

// --------------------------------------------------------------- platform

pub async fn platform_list_tenants(
    State(state): State<AppState>,
    _: Operator,
) -> ApiResult<Response> {
    state.flush_usage().await;
    let rows = state.db.platform().usage_by_tenant().await?;
    let tenants: Vec<Value> = rows
        .iter()
        .map(|(t, u)| {
            json!({
                "id": t.id.as_str(), "slug": t.slug, "display_name": t.display_name,
                "custom_domain": t.custom_domain, "suspended": t.suspended,
                "created_at": t.created_at, "usage": u,
            })
        })
        .collect();
    Ok(ok(
        json!({ "tenants": tenants, "base_domain": state.cfg.base_domain }),
    ))
}

#[derive(Deserialize)]
pub struct NewTenant {
    slug: String,
    display_name: String,
    owner_email: String,
}

pub async fn platform_create_tenant(
    State(state): State<AppState>,
    _: Operator,
    J(b): J<NewTenant>,
) -> ApiResult<Response> {
    if normalize_email(&b.owner_email).is_none() {
        return Err(ApiError::BadRequest("owner_email"));
    }
    let t = state
        .db
        .platform()
        .create_tenant(&b.slug, &b.display_name)
        .await?;
    let tdb = state.db.tenant(&t.id);
    let owner = tdb
        .create_user(&b.owner_email, "", Role::Owner, None)
        .await?;
    let token = auth::new_claim_token(&t.id, &tdb, &owner.id).await?;
    Ok(json_response(
        StatusCode::CREATED,
        json!({
            "id": t.id.as_str(), "slug": t.slug,
            "host": format!("{}.{}", t.slug, state.cfg.base_domain),
            "owner_claim_path": format!("/#/claim/{token}"),
        })
        .to_string(),
    ))
}

#[derive(Deserialize)]
pub struct TenantPatch {
    #[serde(default)]
    suspended: Option<bool>,
    /// Empty string clears it.
    #[serde(default)]
    custom_domain: Option<String>,
}

pub async fn platform_update_tenant(
    State(state): State<AppState>,
    _: Operator,
    Id(id): Id,
    J(b): J<TenantPatch>,
) -> ApiResult<Response> {
    let p = state.db.platform();
    let t = p.tenant_by_id(&id).await?.ok_or(ApiError::NotFound)?;
    if let Some(s) = b.suspended {
        p.set_suspended(&t.id, s).await?;
    }
    if let Some(d) = &b.custom_domain {
        let d = d.trim();
        let base = &state.cfg.base_domain;
        if d == base || d.ends_with(&format!(".{base}")) {
            return Err(ApiError::BadRequest("custom_domain"));
        }
        p.set_custom_domain(&t.id, (!d.is_empty()).then_some(d))
            .await?;
    }
    Ok(ok(json!({ "ok": true })))
}

/// The entry point the mover will call next phase: import one tenant's
/// document, named by the operator.
pub async fn platform_import(
    State(state): State<AppState>,
    _: Operator,
    Id(id): Id,
    ImportBody(doc): ImportBody,
) -> ApiResult<Response> {
    let t = state
        .db
        .platform()
        .tenant_by_id(&id)
        .await?
        .ok_or(ApiError::NotFound)?;
    import_into(&state, &state.db.tenant(&t.id), &doc).await
}
