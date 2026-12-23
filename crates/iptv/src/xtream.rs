//! Xtream Codes `player_api.php` client: creds, URL building, the lenient
//! coercions the panels need (numbers arrive as strings and vice versa), the
//! catalog parsers, and a fetch that trusts the operator-configured panel but
//! re-checks every redirect hop with the SSRF guard.

use chrono::{DateTime, SecondsFormat, Utc};
use emerald_fetch::{InternalFetcher, MAX_REDIRECTS, PublicFetcher, Response, Url, header};
use serde_json::Value;

use crate::config::Config;

#[derive(Clone)]
pub struct Creds {
    pub host: String,
    pub username: String,
    pub password: String,
}

impl Creds {
    pub fn from_config(c: &Config) -> Result<Self, String> {
        if c.xtream_host.is_empty() || c.xtream_username.is_empty() || c.xtream_password.is_empty()
        {
            return Err("xtream_credentials_missing".into());
        }
        Ok(Creds {
            host: c.xtream_host.trim_end_matches('/').to_string(),
            username: c.xtream_username.clone(),
            password: c.xtream_password.clone(),
        })
    }
}

pub fn build_player_api_url(
    creds: &Creds,
    action: Option<&str>,
    extra: &[(&str, String)],
) -> Result<Url, String> {
    let mut url = Url::parse(&format!("{}/player_api.php", creds.host))
        .map_err(|_| "xtream_bad_host".to_string())?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("username", &creds.username)
            .append_pair("password", &creds.password);
        if let Some(a) = action {
            q.append_pair("action", a);
        }
        for (k, v) in extra {
            q.append_pair(k, v);
        }
    }
    Ok(url)
}

#[derive(Debug, PartialEq)]
pub struct AccountInfo {
    pub expires_at: Option<DateTime<Utc>>,
    pub max_connections: f64,
    pub active_connections: f64,
    pub status: String,
}

pub fn parse_account_info(payload: &Value) -> AccountInfo {
    let root = &payload["user_info"];
    // Some resellers send `active_connections` instead of `active_cons`.
    let active = match &root["active_cons"] {
        Value::Null => &root["active_connections"],
        v => v,
    };
    AccountInfo {
        expires_at: safe_epoch(&root["exp_date"]),
        max_connections: js_number_or_zero(&root["max_connections"]),
        active_connections: js_number_or_zero(active),
        status: root["status"].as_str().unwrap_or("").to_string(),
    }
}

// ---- lenient coercions (num / numOrNull / str / safeEpoch* in xtream.ts) ----

/// JS `Number(s)` for the strings panels send: trimmed, empty is 0.
pub(crate) fn parse_js_number(s: &str) -> f64 {
    let t = s.trim();
    if t.is_empty() {
        0.0
    } else {
        t.parse::<f64>().unwrap_or(f64::NAN)
    }
}

/// `num`: numbers pass, numeric strings parse, anything else is 0.
pub fn num(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => Some(parse_js_number(s))
            .filter(|n| n.is_finite())
            .unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `numOrNull`: null stays null, everything else goes through `num`.
pub fn num_or_null(v: &Value) -> Option<f64> {
    (!v.is_null()).then(|| num(v))
}

/// `Number(x ?? 0) || 0` as used by parseAccountInfo.
fn js_number_or_zero(v: &Value) -> f64 {
    let n = match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => parse_js_number(s),
        Value::Bool(b) => f64::from(u8::from(*b)),
        _ => 0.0,
    };
    if n.is_nan() { 0.0 } else { n }
}

/// `str`: strings pass, null is None, anything else is JS `String(v)`.
pub fn str_(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(js_string(other)),
    }
}

fn js_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => i.to_string(),
            (None, Some(f)) if f.fract() == 0.0 && f.abs() < 1e21 => format!("{f:.0}"),
            (None, Some(f)) => f.to_string(),
            _ => n.to_string(),
        },
        Value::Array(a) => a.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// `safeEpochDate`: unix seconds (number or numeric string), positive and
/// inside the JS Date range, else None.
pub fn safe_epoch(v: &Value) -> Option<DateTime<Utc>> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => parse_js_number(s),
        _ => return None,
    };
    let ms = (n * 1000.0).trunc();
    if !n.is_finite() || n <= 0.0 || ms > 8.64e15 {
        return None;
    }
    DateTime::from_timestamp_millis(ms as i64)
}

/// `toISOString()` form: millisecond precision, `Z`.
pub fn iso(d: DateTime<Utc>) -> String {
    d.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn epoch_iso(v: Option<f64>) -> Option<String> {
    v.and_then(|n| safe_epoch(&Value::from(n))).map(iso)
}

fn int(v: &Value) -> i64 {
    num(v) as i64
}
fn int_or_null(v: &Value) -> Option<i64> {
    num_or_null(v).map(|n| n as i64)
}
fn flag(v: &Value) -> i64 {
    i64::from(num(v) != 0.0)
}
/// `a ?? b`: the first unless it is null/missing.
fn or<'a>(a: &'a Value, b: &'a Value) -> &'a Value {
    if a.is_null() { b } else { a }
}

/// Lowercase + trim so a tvg-id joins the lowercase XMLTV feed; blank is None.
pub fn normalize_epg_channel_id(id: Option<String>) -> Option<String> {
    id.map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
}

// ---- rows + parsers ----

#[derive(Clone, Debug, PartialEq)]
pub struct CategoryRow {
    pub category_id: i64,
    pub name: String,
    pub parent_id: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChannelRow {
    pub stream_id: i64,
    pub num: i64,
    pub name: String,
    pub stream_icon: Option<String>,
    pub epg_channel_id: Option<String>,
    pub category_id: Option<i64>,
    pub is_adult: i64,
    pub tv_archive: i64,
    pub tv_archive_duration: Option<i64>,
    pub added_ts: Option<String>,
    pub fetched_at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VodRow {
    pub stream_id: i64,
    pub name: String,
    pub stream_icon: Option<String>,
    pub rating: Option<f64>,
    pub category_id: Option<i64>,
    pub container_extension: Option<String>,
    pub added_ts: Option<String>,
    pub tmdb_id: Option<i64>,
    pub year: Option<i64>,
    pub plot: Option<String>,
    pub director: Option<String>,
    pub cast_csv: Option<String>,
    pub fetched_at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SeriesRow {
    pub series_id: i64,
    pub name: String,
    pub cover: Option<String>,
    pub plot: Option<String>,
    pub rating: Option<f64>,
    pub category_id: Option<i64>,
    pub tmdb_id: Option<i64>,
    pub last_modified: Option<String>,
    pub fetched_at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EpisodeRow {
    pub episode_id: String,
    pub series_id: i64,
    pub season: i64,
    pub episode_num: i64,
    pub title: Option<String>,
    pub container_extension: Option<String>,
    pub added_ts: Option<String>,
    pub plot: Option<String>,
    pub duration_secs: Option<i64>,
}

fn items(raw: &Value) -> &[Value] {
    raw.as_array().map(Vec::as_slice).unwrap_or(&[])
}

pub fn parse_categories(raw: &Value) -> Vec<CategoryRow> {
    items(raw)
        .iter()
        .map(|o| CategoryRow {
            category_id: int(&o["category_id"]),
            name: str_(&o["category_name"]).unwrap_or_default(),
            parent_id: int(&o["parent_id"]),
        })
        .collect()
}

pub fn parse_live_streams(raw: &Value, fetched_at: &str) -> Vec<ChannelRow> {
    items(raw)
        .iter()
        .map(|o| ChannelRow {
            stream_id: int(&o["stream_id"]),
            num: int(&o["num"]),
            name: str_(&o["name"]).unwrap_or_default(),
            stream_icon: str_(&o["stream_icon"]),
            epg_channel_id: normalize_epg_channel_id(str_(&o["epg_channel_id"])),
            category_id: int_or_null(&o["category_id"]),
            is_adult: flag(&o["is_adult"]),
            tv_archive: flag(&o["tv_archive"]),
            tv_archive_duration: int_or_null(&o["tv_archive_duration"]),
            added_ts: epoch_iso(num_or_null(&o["added"])),
            fetched_at: fetched_at.to_string(),
        })
        .collect()
}

pub fn parse_vod_streams(raw: &Value, fetched_at: &str) -> Vec<VodRow> {
    items(raw)
        .iter()
        .map(|o| VodRow {
            stream_id: int(&o["stream_id"]),
            name: str_(&o["name"]).unwrap_or_default(),
            stream_icon: str_(&o["stream_icon"]),
            rating: num_or_null(&o["rating"]),
            category_id: int_or_null(&o["category_id"]),
            container_extension: str_(&o["container_extension"]),
            added_ts: epoch_iso(num_or_null(&o["added"])),
            tmdb_id: int_or_null(or(&o["tmdb"], &o["tmdb_id"])),
            year: int_or_null(&o["year"]),
            plot: str_(&o["plot"]),
            director: str_(&o["director"]),
            cast_csv: str_(&o["cast"]),
            fetched_at: fetched_at.to_string(),
        })
        .collect()
}

pub fn parse_series_list(raw: &Value, fetched_at: &str) -> Vec<SeriesRow> {
    items(raw)
        .iter()
        .map(|o| SeriesRow {
            series_id: int(&o["series_id"]),
            name: str_(&o["name"]).unwrap_or_default(),
            cover: str_(&o["cover"]),
            plot: str_(&o["plot"]),
            rating: num_or_null(&o["rating"]),
            category_id: int_or_null(&o["category_id"]),
            tmdb_id: int_or_null(or(&o["tmdb"], &o["tmdb_id"])),
            last_modified: str_(&o["last_modified"]),
            fetched_at: fetched_at.to_string(),
        })
        .collect()
}

/// `get_series_info`: episodes keyed by season, flattened. A season whose value
/// is not a list is skipped; an episode list sent as an array is indexed by
/// position, as `Object.entries` would.
pub fn parse_series_info(raw: &Value, series_id: i64) -> Vec<EpisodeRow> {
    let seasons: Vec<(String, &Value)> = match &raw["episodes"] {
        Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), v)).collect(),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for (season, eps) in seasons {
        let Some(eps) = eps.as_array() else { continue };
        let season = num(&Value::String(season)) as i64;
        for o in eps {
            let info = &o["info"];
            out.push(EpisodeRow {
                episode_id: match o.get("id") {
                    None => "undefined".into(),
                    Some(Value::Null) => "null".into(),
                    Some(v) => js_string(v),
                },
                series_id,
                season,
                episode_num: int(&o["episode_num"]),
                title: str_(&o["title"]),
                container_extension: str_(&o["container_extension"]),
                added_ts: epoch_iso(num_or_null(&o["added"])),
                plot: str_(or(&info["plot"], &info["description"])),
                duration_secs: int_or_null(&info["duration_secs"]),
            });
        }
    }
    out
}

// ---- network ----

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Live,
    Vod,
    Series,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Live => "live",
            Kind::Vod => "vod",
            Kind::Series => "series",
        }
    }
}

pub struct Client {
    creds: Creds,
    http: Upstream,
    /// Bulk actions that would remove existing rows on an empty response.
    pub(crate) populated_lists: Vec<String>,
}

enum ListFailure {
    Transient(String),
    Rejected(String),
}

pub(crate) enum EpisodeReply {
    Rows(Vec<EpisodeRow>),
    Pause { reason: String, until: i64 },
}

pub(crate) fn retry_at(value: &str, now: i64) -> Option<i64> {
    if let Ok(seconds) = value.trim().parse::<i64>() {
        return (seconds >= 0).then(|| now.saturating_add(seconds));
    }
    DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|d| d.timestamp())
}

impl Client {
    pub fn new(creds: Creds, timeout_ms: u64) -> Result<Self, String> {
        let timeout = std::time::Duration::from_millis(timeout_ms);
        let http = Upstream::new(&creds.host, Some(timeout), None)?;
        Ok(Client {
            creds,
            http,
            populated_lists: Vec::new(),
        })
    }

    async fn get_json(&self, url: Url, label: &str) -> Result<Value, String> {
        let res = send_guarded(&self.http, url, label).await?;
        let status = res.status();
        if !status.is_success() {
            return Err(format!("{label}_{}", status.as_u16()));
        }
        res.json::<Value>()
            .await
            .map_err(|e| format!("{label}_bad_json: {}", e.without_url()))
    }

    // Keep the cause, never the body or URL (both can carry credentials).
    async fn list_once(&self, url: Url, action: &str) -> Result<Value, ListFailure> {
        use ListFailure::{Rejected, Transient};
        let label = format!("xtream.{action}");
        let response = fetch_guarded(&self.http, url, None, false)
            .await
            .map_err(|e| match e {
                FetchError::Timeout => Transient(format!("{label}_request_timeout")),
                FetchError::Failed(_) => Transient(format!("{label}_transport")),
                other => Rejected(other.diagnostic(&label)),
            })?;
        let status = response.status();
        if !status.is_success() || status == emerald_fetch::StatusCode::PARTIAL_CONTENT {
            let message = format!("{label}_{}", status.as_u16());
            return Err(
                if matches!(status.as_u16(), 206 | 408 | 500 | 502 | 503 | 504)
                    && !response.headers().contains_key(header::RETRY_AFTER)
                {
                    Transient(message)
                } else {
                    Rejected(message)
                },
            );
        }
        let bytes = response.bytes().await.map_err(|e| {
            if e.is_timeout() {
                Transient(format!("{label}_body_timeout"))
            } else {
                Transient(format!("{label}_body_interrupted"))
            }
        })?;
        let raw: Value = serde_json::from_slice(&bytes).map_err(|e| {
            if e.is_eof() && matches!(bytes.trim_ascii_start().first(), None | Some(b'[')) {
                Transient(format!("{label}_truncated_json"))
            } else {
                Rejected(format!("{label}_invalid_json"))
            }
        })?;
        let Some(rows) = raw.as_array() else {
            return Err(Rejected(format!("{label}_not_a_list")));
        };
        // Panels sometimes wrap an error object in an array. The permissive
        // row parsers would otherwise coerce a missing primary key to zero
        // and reconcile away the actual catalog.
        let key = match action {
            "get_series" => "series_id",
            "get_live_streams" | "get_vod_streams" => "stream_id",
            _ => "category_id",
        };
        if rows.iter().any(|row| match &row[key] {
            Value::Number(n) => n.as_i64().is_none(),
            Value::String(s) => s.trim().parse::<i64>().is_err(),
            _ => true,
        }) {
            return Err(Rejected(format!("{label}_invalid_row")));
        }
        Ok(raw)
    }

    /// One extra attempt per bulk read. Confirming an unexpectedly empty
    /// lineup shares this budget. Account and episode requests are excluded.
    async fn get_list(&self, action: &str) -> Result<Value, String> {
        use ListFailure::{Rejected, Transient};
        let label = format!("xtream.{action}");
        let url = build_player_api_url(&self.creds, Some(action), &[])?;
        let confirm_empty = self.populated_lists.iter().any(|s| s == action);
        let needs_confirmation =
            |v: &Value| confirm_empty && v.as_array().is_some_and(Vec::is_empty);
        let saw_empty = match self.list_once(url.clone(), action).await {
            Ok(rows) if needs_confirmation(&rows) => {
                tracing::warn!(
                    action,
                    "confirming empty list before clearing a populated catalog"
                );
                true
            }
            Ok(rows) => return Ok(rows),
            Err(Rejected(e)) => return Err(e),
            Err(Transient(reason)) => {
                tracing::warn!(action, %reason, "retrying transient catalog read");
                false
            }
        };
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        match self.list_once(url, action).await {
            Ok(rows) if !saw_empty && needs_confirmation(&rows) => {
                Err(format!("{label}_unconfirmed_empty"))
            }
            Ok(rows) => Ok(rows),
            Err(Rejected(e) | Transient(e)) => Err(e),
        }
    }

    pub async fn account_info(&self) -> Result<AccountInfo, String> {
        let url = build_player_api_url(&self.creds, None, &[])?;
        let json = self.get_json(url, "xtream_account").await?;
        Ok(parse_account_info(&json))
    }

    pub async fn categories(&self, kind: Kind) -> Result<Vec<CategoryRow>, String> {
        let action = match kind {
            Kind::Live => "get_live_categories",
            Kind::Vod => "get_vod_categories",
            Kind::Series => "get_series_categories",
        };
        Ok(parse_categories(&self.get_list(action).await?))
    }

    pub async fn live_streams(&self, fetched_at: &str) -> Result<Vec<ChannelRow>, String> {
        Ok(parse_live_streams(
            &self.get_list("get_live_streams").await?,
            fetched_at,
        ))
    }

    pub async fn vod_streams(&self, fetched_at: &str) -> Result<Vec<VodRow>, String> {
        Ok(parse_vod_streams(
            &self.get_list("get_vod_streams").await?,
            fetched_at,
        ))
    }

    pub async fn series_list(&self, fetched_at: &str) -> Result<Vec<SeriesRow>, String> {
        Ok(parse_series_list(
            &self.get_list("get_series").await?,
            fetched_at,
        ))
    }

    pub async fn series_info(&self, series_id: i64) -> Result<Vec<EpisodeRow>, String> {
        match self.episode_list(series_id, Utc::now().timestamp()).await? {
            EpisodeReply::Rows(rows) => Ok(rows),
            EpisodeReply::Pause { reason, .. } => Err(format!("xtream.get_series_info_{reason}")),
        }
    }

    /// No retries here. A busy or rate-limited panel must stop the entire
    /// expansion, including requests for other titles.
    pub(crate) async fn episode_list(
        &self,
        series_id: i64,
        now: i64,
    ) -> Result<EpisodeReply, String> {
        let url = build_player_api_url(
            &self.creds,
            Some("get_series_info"),
            &[("series_id", series_id.to_string())],
        )?;
        let pause = |reason: String, until: Option<i64>| {
            Ok(EpisodeReply::Pause {
                reason,
                until: until.unwrap_or(now + 15 * 60),
            })
        };
        let Ok(res) = send_guarded(&self.http, url, "xtream.get_series_info").await else {
            return pause("transport".into(), None);
        };
        let status = res.status().as_u16();
        if !res.status().is_success() {
            let retry = res.headers().get(header::RETRY_AFTER);
            if matches!(status, 401 | 403 | 408 | 429 | 502 | 503 | 504) || retry.is_some() {
                let until = retry
                    .and_then(|h| h.to_str().ok())
                    .and_then(|v| retry_at(v, now));
                return pause(status.to_string(), until);
            }
            return Err(format!("xtream.get_series_info_{status}"));
        }
        let body: Value = match res.json().await {
            Ok(body) => body,
            Err(e) if e.is_timeout() || e.is_body() => return pause("interrupted".into(), None),
            Err(_) => return Err("xtream.get_series_info_bad_json".into()),
        };
        if matches!(
            str_(&body["user_info"]["auth"]).as_deref(),
            Some("0" | "false")
        ) {
            return pause("account_denied".into(), None);
        }
        if !matches!(
            body.get("episodes"),
            Some(Value::Object(_) | Value::Array(_))
        ) {
            return Err("xtream.get_series_info_missing_episodes".into());
        }
        let rows = parse_series_info(&body, series_id);
        if rows
            .iter()
            .any(|e| matches!(e.episode_id.as_str(), "" | "undefined" | "null"))
        {
            return Err("xtream.get_series_info_invalid_row".into());
        }
        Ok(EpisodeReply::Rows(rows))
    }
}

/// The two ways this service reaches the provider side: the operator's own
/// URL (sometimes plain http, sometimes on the LAN) at exactly its origin, and
/// everything a playlist or a redirect names, which must be public and is
/// dialed at the address that was checked. Neither follows a redirect by
/// itself: [`fetch_guarded`] moves a request from the first to the second.
#[derive(Clone)]
pub struct Upstream {
    trusted: InternalFetcher,
    public: PublicFetcher,
}

impl Upstream {
    /// `trusted` is the CONFIGURED URL (XTREAM_HOST, an external EPG feed).
    /// `timeout` bounds one hop including its body; None leaves the bound to
    /// the caller. Errors carry no URL.
    pub fn new(
        trusted: &str,
        timeout: Option<std::time::Duration>,
        user_agent: Option<&str>,
    ) -> Result<Upstream, String> {
        let mut internal = InternalFetcher::builder().origin(trusted).no_redirects();
        let mut public = PublicFetcher::builder().no_redirects();
        if let Some(t) = timeout {
            (internal, public) = (internal.timeout(t), public.timeout(t));
        }
        if let Some(ua) = user_agent {
            (internal, public) = (internal.user_agent(ua), public.user_agent(ua));
        }
        Ok(Upstream {
            trusted: internal.build().map_err(|e| e.without_url().to_string())?,
            public: public.build().map_err(|e| e.without_url().to_string())?,
        })
    }
}

/// GET a trusted, operator-configured URL (the panel, an external EPG feed)
/// and return the first non-redirect response. A 30x is upstream-controlled,
/// so every redirect target must be public. Errors never carry the URL: a
/// panel URL holds the provider password.
pub async fn send_guarded(http: &Upstream, url: Url, label: &str) -> Result<Response, String> {
    fetch_guarded(http, url, None, false)
        .await
        .map_err(|e| e.diagnostic(label))
}

#[derive(Debug)]
pub enum FetchError {
    /// The fetcher refused a hop.
    Blocked(String),
    /// A transport error (the message never carries the URL).
    Failed(String),
    Timeout,
    BadRedirect,
    TooManyRedirects,
}

impl FetchError {
    fn diagnostic(self, label: &str) -> String {
        match self {
            Self::Blocked(e) => format!("{label}_blocked: {e}"),
            Self::Failed(e) => format!("{label}_failed: {e}"),
            Self::Timeout => format!("{label}_request_timeout"),
            Self::BadRedirect => format!("{label}_bad_redirect"),
            Self::TooManyRedirects => format!("{label}_too_many_redirects"),
        }
    }

    /// The TS SsrfBlockedError cases (a refused hop or a redirect loop).
    pub fn is_blocked(&self) -> bool {
        matches!(self, FetchError::Blocked(_) | FetchError::TooManyRedirects)
    }
}

impl From<emerald_fetch::FetchError> for FetchError {
    fn from(e: emerald_fetch::FetchError) -> Self {
        if let Some(refusal) = e.blocked() {
            FetchError::Blocked(refusal.to_string())
        } else if e.is_timeout() {
            FetchError::Timeout
        } else {
            FetchError::Failed(e.without_url().to_string())
        }
    }
}

/// GET with redirects driven by hand: every redirect hop is a public fetch,
/// and so is the first unless it is the operator-trusted panel (`guard_first`
/// false: guardedFetchTrustedOrigin; true: guardedFetch). `range` is forwarded
/// as the Range header. The response's `url()` is the URL that answered, after
/// any redirects.
pub async fn fetch_guarded(
    http: &Upstream,
    mut url: Url,
    range: Option<&str>,
    guard_first: bool,
) -> Result<Response, FetchError> {
    for hop in 0..=MAX_REDIRECTS {
        let mut req = if hop > 0 || guard_first {
            http.public.get(url.clone())
        } else {
            http.trusted.get(url.clone())
        };
        if let Some(r) = range {
            req = req.header(header::RANGE, r);
        }
        let res = req.send().await?;
        if res.status().is_redirection()
            && let Some(loc) = res
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
        {
            url = url.join(loc).map_err(|_| FetchError::BadRedirect)?;
            continue;
        }
        return Ok(res);
    }
    Err(FetchError::TooManyRedirects)
}

/// Treat the local server at `base` as a public host (a fake CDN), so
/// redirect and rewrite paths run against it.
#[cfg(test)]
pub(crate) fn test_public(base: &str) {
    emerald_fetch::test_seams::treat_url_as_public(base);
}

/// Take a loopback port off the public list. The list outlives the server
/// that registered a port, and the system hands freed ports out again: a test
/// calls this for every port it has just been given, so a port a finished
/// test called public is private again when another test's internal server
/// gets it.
#[cfg(test)]
pub(crate) fn test_private(base: &str) {
    emerald_fetch::test_seams::treat_url_as_private(base);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testpanel::Panel;
    use serde_json::json;

    fn creds() -> Creds {
        Creds {
            host: "https://panel.example".into(),
            username: "u".into(),
            password: "p".into(),
        }
    }

    #[test]
    fn builds_player_api_urls() {
        assert_eq!(
            build_player_api_url(&creds(), Some("get_live_categories"), &[])
                .unwrap()
                .as_str(),
            "https://panel.example/player_api.php?username=u&password=p&action=get_live_categories"
        );
        assert_eq!(
            build_player_api_url(
                &creds(),
                Some("get_vod_streams"),
                &[("category_id", "12".into())]
            )
            .unwrap()
            .as_str(),
            "https://panel.example/player_api.php?username=u&password=p&action=get_vod_streams&category_id=12"
        );
    }

    #[test]
    fn creds_strip_trailing_slashes_and_require_all_three() {
        let c = crate::config::test_config(&[
            ("XTREAM_HOST", "https://panel.example//"),
            ("XTREAM_USERNAME", "u"),
            ("XTREAM_PASSWORD", "p"),
        ]);
        assert_eq!(
            Creds::from_config(&c).unwrap().host,
            "https://panel.example"
        );
        let c = crate::config::test_config(&[("XTREAM_HOST", "https://panel.example")]);
        assert_eq!(
            Creds::from_config(&c).err().as_deref(),
            Some("xtream_credentials_missing")
        );
    }

    #[test]
    fn parses_account_info_tolerating_strings() {
        let a = parse_account_info(
            &json!({"user_info": {"exp_date": "1893456000", "max_connections": "4", "status": "Active"}}),
        );
        assert!(a.expires_at.is_some());
        assert_eq!((a.max_connections, a.status.as_str()), (4.0, "Active"));
        let b = parse_account_info(
            &json!({"user_info": {"exp_date": 1893456000, "max_connections": 2, "active_connections": "2"}}),
        );
        assert_eq!((b.max_connections, b.active_connections), (2.0, 2.0));
        assert_eq!(parse_account_info(&json!(null)).max_connections, 0.0);
    }

    #[test]
    fn parses_categories() {
        let rows = parse_categories(&json!([
            {"category_id": "1", "category_name": "News", "parent_id": 0},
            {"category_id": 2, "category_name": "Sports", "parent_id": "0"},
        ]));
        assert_eq!(
            rows,
            vec![
                CategoryRow {
                    category_id: 1,
                    name: "News".into(),
                    parent_id: 0
                },
                CategoryRow {
                    category_id: 2,
                    name: "Sports".into(),
                    parent_id: 0
                },
            ]
        );
    }

    #[test]
    fn parses_live_streams_with_archive_flags_and_normalized_tvg() {
        let c = &parse_live_streams(
            &json!([{
                "stream_id": 100, "num": 1, "name": "C1", "stream_icon": "http://x/y.png",
                "epg_channel_id": "  CNBC.us  ", "category_id": "1", "is_adult": "0",
                "tv_archive": "1", "tv_archive_duration": "7", "added": "1716000000",
            }]),
            "2026-05-24T00:00:00Z",
        )[0];
        assert_eq!(
            (c.stream_id, c.num, c.category_id, c.is_adult, c.tv_archive),
            (100, 1, Some(1), 0, 1)
        );
        assert_eq!(c.tv_archive_duration, Some(7));
        assert_eq!(c.epg_channel_id.as_deref(), Some("cnbc.us"));
        assert_eq!(c.added_ts.as_deref(), Some("2024-05-18T02:40:00.000Z"));
        assert_eq!(c.fetched_at, "2026-05-24T00:00:00Z");
        let rows = parse_live_streams(
            &json!([{"stream_id": 2, "epg_channel_id": ""}, {"stream_id": 3}]),
            "t",
        );
        assert!(rows.iter().all(|r| r.epg_channel_id.is_none()));
    }

    #[test]
    fn parses_vod_and_series_with_tmdb() {
        let v = &parse_vod_streams(
            &json!([{"stream_id": 9, "name": "Movie", "container_extension": "mp4", "tmdb": "603", "rating": "7.8"}]),
            "t",
        )[0];
        assert_eq!(
            (v.stream_id, v.tmdb_id, v.rating),
            (9, Some(603), Some(7.8))
        );
        assert_eq!(v.container_extension.as_deref(), Some("mp4"));
        let s = &parse_series_list(
            &json!([{"series_id": 11, "name": "Show", "rating": 8.1, "category_id": 4, "tmdb": 1399}]),
            "t",
        )[0];
        assert_eq!(
            (s.series_id, s.tmdb_id, s.category_id),
            (11, Some(1399), Some(4))
        );
    }

    #[test]
    fn lenient_coercions_match_js() {
        assert_eq!(num(&json!("abc")), 0.0);
        assert_eq!(num(&json!(" 12 ")), 12.0);
        assert_eq!(num(&json!(true)), 0.0);
        assert_eq!(num_or_null(&json!("abc")), Some(0.0));
        assert_eq!(num_or_null(&json!(null)), None);
        assert_eq!(str_(&json!(603)), Some("603".into()));
        assert_eq!(str_(&json!(7.5)), Some("7.5".into()));
        assert_eq!(safe_epoch(&json!(0)), None);
        assert_eq!(safe_epoch(&json!("-5")), None);
        assert_eq!(safe_epoch(&json!(1e300)), None);
    }

    #[test]
    fn series_info_flattens_seasons_with_info_fallbacks() {
        let eps = parse_series_info(
            &json!({"episodes": {
                "1": [{"id": "e1", "episode_num": "1", "title": "Pilot", "container_extension": "mp4",
                       "added": "1716000000", "info": {"plot": "desc", "duration_secs": "1320"}}],
                "2": [{"id": "e2", "episode_num": 2, "info": {"description": "fallback-desc"}}],
            }}),
            11,
        );
        assert_eq!(eps.len(), 2);
        assert_eq!(
            (
                eps[0].episode_id.as_str(),
                eps[0].season,
                eps[0].episode_num
            ),
            ("e1", 1, 1)
        );
        assert_eq!(
            (eps[0].plot.as_deref(), eps[0].duration_secs),
            (Some("desc"), Some(1320))
        );
        assert!(eps[0].added_ts.is_some());
        assert_eq!(
            (eps[1].season, eps[1].plot.as_deref(), eps[1].duration_secs),
            (2, Some("fallback-desc"), None)
        );
        assert!(parse_series_info(&json!({"episodes": {"1": "not-an-array"}}), 7).is_empty());
        assert!(parse_series_info(&json!({}), 7).is_empty());
    }

    #[tokio::test]
    async fn the_catalog_distinguishes_incomplete_bodies_and_respects_retry_after() {
        let p = Panel::start().await;
        let client = Client::new(Creds::from_config(&p.config()).unwrap(), 600).unwrap();
        p.set_retry_after("get_vod_streams");
        assert_eq!(
            client.vod_streams("t").await.unwrap_err(),
            "xtream.get_vod_streams_503"
        );
        assert_eq!(p.hits(), 1);
        p.set_hung_body("get_vod_streams");
        assert_eq!(
            client.vod_streams("t").await.unwrap_err(),
            "xtream.get_vod_streams_body_timeout"
        );
        assert_eq!(p.hits(), 3);
    }

    #[test]
    fn retry_after_understands_delta_seconds_and_http_dates() {
        assert_eq!(retry_at("120", 1000), Some(1120));
        assert_eq!(retry_at("Thu, 01 Jan 1970 00:20:00 GMT", 1000), Some(1200));
        assert_eq!(retry_at("-10", 1000), None);
        assert_eq!(retry_at("later", 1000), None);
    }

    #[tokio::test]
    async fn partial_catalog_body_recovers_once_and_a_persistent_failure_stops() {
        let p = Panel::start().await;
        p.set(
            "get_vod_streams",
            json!([{"stream_id": 71, "name": "Back"}]),
        );
        p.next_bytes("get_vod_streams", br#"[{"stream_id": 2"#);
        let client = p.client();
        assert_eq!(client.vod_streams("t").await.unwrap()[0].stream_id, 71);
        assert_eq!(p.hits(), 2);
        p.set_status("get_live_streams", 503);
        assert_eq!(
            client.live_streams("t").await.unwrap_err(),
            "xtream.get_live_streams_503"
        );
        assert_eq!(p.hits(), 4);
    }

    #[tokio::test]
    async fn catalog_retry_excludes_denials_rate_limits_bad_syntax_and_account_requests() {
        let p = Panel::start().await;
        let client = p.client();
        for status in [401, 403, 429] {
            p.next_status("get_live_streams", status);
            let hits = p.hits();
            assert!(client.live_streams("t").await.is_err());
            assert_eq!(p.hits(), hits + 1);
        }
        p.next_bytes("get_live_streams", b"<html>Private panel error</html>");
        let error = client.live_streams("t").await.unwrap_err();
        assert_eq!(error, "xtream.get_live_streams_invalid_json");
        p.next_status("", 503);
        assert!(client.account_info().await.is_err());
        assert_eq!(p.hits(), 5);
    }

    #[tokio::test]
    async fn fetchers_hit_the_right_actions_and_reject_non_lists() {
        let panel = Panel::start().await;
        panel.set(
            "get_live_categories",
            json!([{"category_id": "1", "category_name": "News", "parent_id": 0}]),
        );
        panel.set(
            "get_live_streams",
            json!([{"stream_id": 5, "name": "C", "epg_channel_id": "X.us"}]),
        );
        let x = panel.client();
        assert_eq!(x.categories(Kind::Live).await.unwrap()[0].name, "News");
        assert_eq!(
            x.live_streams("t").await.unwrap()[0]
                .epg_channel_id
                .as_deref(),
            Some("x.us")
        );

        for body in [
            json!({"user_info": {"auth": 0}}),
            json!(null),
            json!("oops"),
        ] {
            panel.set("get_vod_streams", body);
            assert_eq!(
                x.vod_streams("t").await.unwrap_err(),
                "xtream.get_vod_streams_not_a_list"
            );
        }
        panel.set_status("get_series_categories", 503);
        assert_eq!(
            x.categories(Kind::Series).await.unwrap_err(),
            "xtream.get_series_categories_503"
        );

        panel.set("", json!({"user_info": {"max_connections": 3, "active_connections": "2", "status": "Active"}}));
        let a = x.account_info().await.unwrap();
        assert_eq!((a.max_connections, a.active_connections), (3.0, 2.0));
    }

    #[tokio::test]
    async fn a_redirect_into_the_internal_network_is_refused_before_it_is_dialed() {
        let panel = Panel::start().await;
        let x = panel.client();
        for target in [
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
            "http://localhost:8000/admin",
            "http://10.0.0.7/internal",
        ] {
            panel.set_redirect("get_live_streams", target);
            let hits = panel.hits();
            let err = x.live_streams("t").await.unwrap_err();
            assert!(
                err.starts_with("xtream.get_live_streams_blocked"),
                "{target}: {err}"
            );
            assert!(
                !err.contains("password"),
                "errors must not leak the creds: {err}"
            );
            assert_eq!(panel.hits(), hits + 1, "only the trusted panel was dialed");
        }
    }
}
