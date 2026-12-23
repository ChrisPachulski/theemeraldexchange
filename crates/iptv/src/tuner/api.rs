//! `/api/iptv/tuners…`: the admin surface for network tuners. The gateway's
//! `/api/iptv/*` wildcard forwards these with the caller's principal; every
//! route here is admin-only (`require_admin`).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde_json::{Value, json};

use super::{TunerError, store};
use crate::api::{ApiError, ApiResult, AppState, Claims, error, error_body, require_admin};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/iptv/tuners", get(list).post(add))
        .route("/api/iptv/tuners/discover", post(discover))
        .route(
            "/api/iptv/tuners/{device}/scan",
            get(scan_status).post(scan),
        )
        .route(
            "/api/iptv/tuners/{device}/lineup",
            get(lineup).post(refresh_lineup),
        )
        .route(
            "/api/iptv/tuners/{device}/channels/{stream_id}",
            put(set_channel),
        )
}

impl From<TunerError> for ApiError {
    fn from(e: TunerError) -> Self {
        let (status, code) = match &e {
            TunerError::BadHost => (StatusCode::BAD_REQUEST, "bad_host"),
            TunerError::Unreachable(_) => (StatusCode::BAD_GATEWAY, "tuner_unreachable"),
            TunerError::NotATuner(_) => (StatusCode::BAD_GATEWAY, "not_a_tuner"),
            TunerError::UnknownDevice => (StatusCode::NOT_FOUND, "unknown_device"),
            TunerError::UnknownChannel => (StatusCode::NOT_FOUND, "unknown_channel"),
            TunerError::InUse => (StatusCode::CONFLICT, "tuner_in_use"),
            TunerError::ScanNotPossible => (StatusCode::CONFLICT, "scan_not_possible"),
            TunerError::Db(m) => {
                tracing::error!("tuner db error: {m}");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
            }
        };
        let detail = match &e {
            TunerError::Unreachable(m) | TunerError::NotATuner(m) => Some(m.clone()),
            _ => None,
        };
        let mut body = json!({ "error": code });
        if let Some(d) = detail {
            body["detail"] = json!(d);
        }
        error_body(status, body)
    }
}

/// A device row with what it is doing now: each tuner's status.json line and
/// the leases this service holds on it. `online` is false when status.json
/// did not answer.
async fn describe(s: &AppState, d: store::DeviceRow) -> Value {
    let tuners = &s.streams.tuners;
    let status = tuners.client.status(&d.base_url).await;
    let mut v = serde_json::to_value(&d).unwrap_or_default();
    v["online"] = json!(status.is_ok());
    v["tuners"] = json!(status.unwrap_or_default());
    v["inUse"] = json!(tuners.leases.in_use(&d.device_id));
    v["leases"] = json!(tuners.leases.leases(Some(&d.device_id)));
    v["channels"] = json!(tuners.hubs.status(&d.device_id));
    v["warm"] = json!({
        "max": tuners.warmer.policy.max,
        "spare": tuners.warmer.policy.spare,
        "held": tuners.warmer.held(&d.device_id),
    });
    v["scanning"] = json!(tuners.scan_watched(&d.device_id));
    v
}

async fn devices_body(s: &AppState) -> Result<Value, ApiError> {
    let rows = s.streams.tuners.load(&s.pool).await?;
    let mut devices = Vec::with_capacity(rows.len());
    for d in rows {
        devices.push(describe(s, d).await);
    }
    Ok(json!({
        "devices": devices,
        "discover": s.streams.tuners.discovery_on(),
    }))
}

async fn list(State(s): State<AppState>, claims: Claims) -> ApiResult {
    require_admin(&s, &claims)?;
    Ok(Json(devices_body(&s).await?).into_response())
}

/// `{"host": "host[:port]"}`: dial it, and keep it if it answers as a tuner.
async fn add(State(s): State<AppState>, claims: Claims, Json(body): Json<Value>) -> ApiResult {
    require_admin(&s, &claims)?;
    let host = body
        .get("host")
        .and_then(Value::as_str)
        .ok_or(TunerError::BadHost)?;
    let d = s.streams.tuners.add_host(&s.pool, host, "manual").await?;
    Ok((StatusCode::CREATED, Json(describe(&s, d).await)).into_response())
}

/// Run one discovery pass now (configured hosts, known devices, the UDP
/// broadcast when on) and refresh every lineup.
async fn discover(State(s): State<AppState>, claims: Claims) -> ApiResult {
    require_admin(&s, &claims)?;
    let pass = s.streams.tuners.refresh(&s.pool).await;
    let mut body = devices_body(&s).await?;
    body["found"] = json!(pass.devices);
    body["failed"] = json!(pass.failed);
    Ok(Json(body).into_response())
}

async fn device_row(s: &AppState, device: &str) -> Result<store::DeviceRow, ApiError> {
    Ok(store::device(&s.pool, device)
        .await
        .map_err(TunerError::from)?
        .ok_or(TunerError::UnknownDevice)?)
}

/// Start a channel scan (`{"source": "Antenna"}` optional; default the
/// device's current source). 409 while anything is tuned on the device.
async fn scan(
    State(s): State<AppState>,
    claims: Claims,
    Path(device): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    let source = body
        .as_ref()
        .and_then(|b| b.get("source"))
        .and_then(Value::as_str)
        .map(String::from);
    let st = s
        .streams
        .tuners
        .start_scan(&s.pool, &device, source.as_deref())
        .await?;
    Ok((StatusCode::ACCEPTED, Json(st)).into_response())
}

/// Scan progress, straight from the device's lineup_status.json.
async fn scan_status(
    State(s): State<AppState>,
    claims: Claims,
    Path(device): Path<String>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    let d = device_row(&s, &device).await?;
    let st = s.streams.tuners.client.lineup_status(&d.base_url).await?;
    Ok(Json(st).into_response())
}

async fn lineup_body(s: &AppState, device: &str) -> Result<Response, ApiError> {
    let d = device_row(s, device).await?;
    let channels = store::lineup(&s.pool, device)
        .await
        .map_err(TunerError::from)?;
    Ok(Json(json!({
        "deviceId": d.device_id,
        "channels": channels,
        "skippedProtected": d.skipped_protected,
        "skippedInvalid": d.skipped_invalid,
        "lastLineupAt": d.last_lineup_at,
    }))
    .into_response())
}

/// The stored (unprotected) lineup and how many protected entries were left out.
async fn lineup(
    State(s): State<AppState>,
    claims: Claims,
    Path(device): Path<String>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    lineup_body(&s, &device).await
}

/// Fetch the device's lineup again now.
async fn refresh_lineup(
    State(s): State<AppState>,
    claims: Claims,
    Path(device): Path<String>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    s.streams.tuners.sync_lineup(&s.pool, &device).await?;
    lineup_body(&s, &device).await
}

/// `{"enabled": bool}`: list the channel in the guide, or take it out.
async fn set_channel(
    State(s): State<AppState>,
    claims: Claims,
    Path((device, stream_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return Err(error(StatusCode::BAD_REQUEST, "invalid_body"));
    };
    let id = super::tuner_id(&stream_id).ok_or(TunerError::UnknownChannel)?;
    s.streams
        .tuners
        .set_enabled(&s.pool, &device, id, enabled)
        .await?;
    Ok(Json(json!({ "ok": true, "streamId": id, "enabled": enabled })).into_response())
}
