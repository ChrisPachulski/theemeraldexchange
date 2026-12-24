//! POST /search: plain-language title search for the asking member(s).
//! Body `{query, member?, members?, k?, caps?}`; answer `{results, parsed}`.
//! Behind the same secret and principal gates as /score; 503 with a `detail`
//! while search is switched off or its index is still loading. `caps` is how the
//! gateway passes each member's effective rating cap (it owns the parental
//! policy); a catalog with its own member table needs none.

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use super::validate::Body;
use super::{ApiError, AppState, authoritative_sub, gate};
use crate::search::{DEFAULT_K, MAX_K, Request};

const QUERY_MAX_CHARS: usize = 500;

fn invalid(field: &str, kind: &str, msg: &str) -> ApiError {
    ApiError::Invalid(vec![
        json!({ "type": kind, "loc": ["body", field], "msg": msg }),
    ])
}

/// The request out of the JSON body, or the 422 that says what is wrong.
pub fn request(body: &Value) -> Result<Request, ApiError> {
    let Some(obj) = body.as_object() else {
        return Err(ApiError::Invalid(vec![json!({
            "type": "model_attributes_type",
            "loc": ["body"],
            "msg": "Input should be a valid dictionary or object to extract fields from",
        })]));
    };
    let query = match obj.get("query") {
        Some(Value::String(q)) if q.chars().count() <= QUERY_MAX_CHARS => q.clone(),
        Some(Value::String(_)) => {
            return Err(invalid(
                "query",
                "string_too_long",
                "String should have at most 500 characters",
            ));
        }
        Some(_) => {
            return Err(invalid(
                "query",
                "string_type",
                "Input should be a valid string",
            ));
        }
        None => return Err(invalid("query", "missing", "Field required")),
    };
    let mut members: Vec<String> = Vec::new();
    let mut add = |m: &str| {
        let m = m.trim();
        if !m.is_empty() && !members.iter().any(|have| have == m) {
            members.push(m.to_string());
        }
    };
    match obj.get("member") {
        None | Some(Value::Null) => {}
        Some(Value::String(m)) => add(m),
        Some(_) => {
            return Err(invalid(
                "member",
                "string_type",
                "Input should be a valid string",
            ));
        }
    }
    match obj.get("members") {
        None | Some(Value::Null) => {}
        Some(Value::Array(list)) if list.iter().all(Value::is_string) => {
            list.iter().filter_map(Value::as_str).for_each(&mut add);
        }
        Some(_) => {
            return Err(invalid(
                "members",
                "list_type",
                "Input should be a list of strings",
            ));
        }
    }
    let k = match obj.get("k") {
        None | Some(Value::Null) => DEFAULT_K,
        Some(v) => match v.as_u64() {
            Some(k) if (1..=MAX_K as u64).contains(&k) => k as usize,
            _ => {
                return Err(invalid(
                    "k",
                    "int_range",
                    "Input should be an integer from 1 to 100",
                ));
            }
        },
    };
    let caps = match obj.get("caps") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) if map.values().all(|v| v.is_null() || v.is_string()) => Some(
            map.iter()
                .map(|(m, cap)| (m.clone(), cap.as_str().map(str::to_string)))
                .collect::<HashMap<_, _>>(),
        ),
        Some(_) => {
            return Err(invalid(
                "caps",
                "dict_type",
                "Input should be an object of member to rating cap or null",
            ));
        }
    };
    Ok(Request {
        query,
        members,
        k,
        caps,
    })
}

pub async fn search(
    State(st): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    let (body, principal) = gate(&st, &headers, &bytes)?;
    if !st.config.search_enabled {
        return Err(ApiError::Detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "search is disabled (set RECOMMENDER_SEARCH_ENABLED=1)".into(),
        ));
    }
    if !st.search.is_ready() {
        // Normally main is already building it; a refresh in progress or a
        // failed first load lands here too, so make sure a build is running.
        let search = st.search.clone();
        tokio::spawn(async move {
            if let Err(e) = search.index().await {
                tracing::error!("search index failed to load: {e}");
            }
        });
        return Err(ApiError::Detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "search index is loading, try again shortly".into(),
        ));
    }
    let Body::Json(body) = body else {
        return Err(invalid("query", "missing", "Field required"));
    };
    let mut req = request(&body)?;
    // A lone member is the caller: bind it to the verified principal, as
    // /score binds its sub.
    if let [member] = req.members.as_mut_slice() {
        *member = authoritative_sub(&st.config, principal.as_ref(), member)?;
    }
    match st.search.search(req).await {
        Ok(res) => Ok(Json(res.to_json())),
        // No cap vouched for a member: the caller's mistake, not ours.
        Err(crate::Error::Invalid(msg)) => Err(invalid("caps", "value_error", &msg)),
        Err(e) => Err(e.into()),
    }
}
