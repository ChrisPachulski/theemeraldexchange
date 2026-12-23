//! `/api/iptv/tuners…`: the admin surface for network tuners. The gateway
//! forwards them for admins only (its policy table), and every route here checks
//! again (`require_admin`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::{TunerError, store};
use crate::api::{ApiError, ApiResult, AppState, Claims, error, error_body, require_admin};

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
            TunerError::TooMany => (StatusCode::CONFLICT, "too_many_tuners"),
            TunerError::Removed => (StatusCode::CONFLICT, "tuner_removed"),
            TunerError::Configured => (StatusCode::CONFLICT, "tuner_configured"),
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
    v["streams"] = json!(tuners.hubs.status(&d.device_id));
    v["pictures"] = json!(s.streams.live.remux.pictures(&d.device_id));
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
        "enabled": s.config.tuners_enabled(),
        "discover": s.streams.tuners.discovery_on(),
    }))
}

pub(crate) async fn list(State(s): State<AppState>, claims: Claims) -> ApiResult {
    require_admin(&s, &claims)?;
    Ok(Json(devices_body(&s).await?).into_response())
}

/// `{"host": "host[:port]"}`: dial it, and keep it if it answers as a tuner.
pub(crate) async fn add(
    State(s): State<AppState>,
    claims: Claims,
    Json(body): Json<Value>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    let host = body
        .get("host")
        .and_then(Value::as_str)
        .ok_or(TunerError::BadHost)?;
    let d = s.streams.tuners.add_host(&s.pool, host, "manual").await?;
    Ok((StatusCode::CREATED, Json(describe(&s, d).await)).into_response())
}

/// Forget a tuner and its channels. It stays away until it is named again, by
/// `add` or HDHOMERUN_HOSTS, even if it goes on answering discovery.
pub(crate) async fn remove(
    State(s): State<AppState>,
    claims: Claims,
    Path(device): Path<String>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    s.streams.tuners.remove(&s.pool, &device).await?;
    Ok(Json(json!({ "ok": true })).into_response())
}

/// Run one discovery pass now (configured hosts, known devices, the UDP
/// broadcast when on) and refresh every lineup.
pub(crate) async fn discover(State(s): State<AppState>, claims: Claims) -> ApiResult {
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
pub(crate) async fn scan(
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
pub(crate) async fn scan_status(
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
    // Each channel's guide: the id in force (`epgId`), whether an admin set
    // it (`manual`) or the sync matched it (`auto`, with how), or `unmatched`
    // when nothing could place it without guessing.
    let guides: std::collections::HashMap<i64, crate::tuner_epg::TunerGuide> =
        crate::tuner_epg::channels(&s.pool)
            .await
            .map_err(TunerError::from)?
            .into_iter()
            .map(|g| (g.stream_id, g))
            .collect();
    let mut unmatched = 0;
    let channels: Vec<Value> = channels
        .iter()
        .map(|c| {
            let mut v = serde_json::to_value(c).unwrap_or_default();
            let g = guides.get(&c.stream_id);
            let id = g.and_then(|g| g.epg_id());
            let source = match g {
                Some(g) if g.manual_epg_id.is_some() => "manual",
                Some(g) if g.matched_epg_id.is_some() => "auto",
                _ => "unmatched",
            };
            if c.enabled && id.is_none() {
                unmatched += 1;
            }
            v["epgId"] = json!(id);
            v["epgSource"] = json!(source);
            v["epgMatchedBy"] = json!(
                g.and_then(|g| g.matched_by.as_deref())
                    .filter(|_| source == "auto")
            );
            v
        })
        .collect();
    Ok(Json(json!({
        "deviceId": d.device_id,
        "channels": channels,
        "unmatched": unmatched,
        "skippedProtected": d.skipped_protected,
        "skippedInvalid": d.skipped_invalid,
        "lastLineupAt": d.last_lineup_at,
    }))
    .into_response())
}

/// The stored (unprotected) lineup and how many protected entries were left out.
pub(crate) async fn lineup(
    State(s): State<AppState>,
    claims: Claims,
    Path(device): Path<String>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    lineup_body(&s, &device).await
}

/// Fetch the device's lineup again now.
pub(crate) async fn refresh_lineup(
    State(s): State<AppState>,
    claims: Claims,
    Path(device): Path<String>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    s.streams.tuners.sync_lineup(&s.pool, &device).await?;
    lineup_body(&s, &device).await
}

/// `{"enabled": bool}`: list the channel in the guide, or take it out.
/// `{"epgId": "wews-dt.us"}`: the guide channel it is on, set by hand (it
/// wins over any automatic match and survives every sync); `null` clears it.
/// Either or both.
pub(crate) async fn set_channel(
    State(s): State<AppState>,
    claims: Claims,
    Path((device, stream_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    let enabled = body.get("enabled").and_then(Value::as_bool);
    let epg = match body.get("epgId") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(id)) => {
            let id = crate::xmltv::normalize_epg_channel_id(id);
            if id.is_empty() || id.len() > 200 {
                return Err(error(StatusCode::BAD_REQUEST, "invalid_epg_id"));
            }
            Some(Some(id))
        }
        Some(_) => return Err(error(StatusCode::BAD_REQUEST, "invalid_epg_id")),
    };
    if (enabled.is_none() && epg.is_none()) || body.get("enabled").is_some() != enabled.is_some() {
        return Err(error(StatusCode::BAD_REQUEST, "invalid_body"));
    }
    let id = super::tuner_id(&stream_id).ok_or(TunerError::UnknownChannel)?;
    // The channel must be this device's.
    let on_device = store::lineup(&s.pool, &device)
        .await
        .map_err(TunerError::from)?
        .iter()
        .any(|c| c.stream_id == id);
    if !on_device {
        device_row(&s, &device).await?;
        return Err(TunerError::UnknownChannel.into());
    }
    if let Some(enabled) = enabled {
        s.streams
            .tuners
            .set_enabled(&s.pool, &device, id, enabled)
            .await?;
    }
    let mut out = json!({ "ok": true, "streamId": id });
    if let Some(enabled) = enabled {
        out["enabled"] = json!(enabled);
    }
    if let Some(epg) = epg {
        let set = crate::tuner_epg::set_manual(&s.pool, id, epg.as_deref(), &super::now_iso())
            .await
            .map_err(TunerError::from)?;
        if !set {
            // Disabled channels are not in the guide: nothing to put it on.
            return Err(error(StatusCode::CONFLICT, "channel_disabled"));
        }
        let programmes: i64 = match &epg {
            Some(e) => sqlx::query_scalar("SELECT COUNT(*) FROM epg_programs WHERE channel_id = ?")
                .bind(e)
                .fetch_one(&s.pool)
                .await
                .map_err(TunerError::from)?,
            None => 0,
        };
        out["epgId"] = json!(epg);
        // 0 until a configured feed delivers that id (at the next sync).
        out["epgProgrammes"] = json!(programmes);
    }
    Ok(Json(out).into_response())
}
