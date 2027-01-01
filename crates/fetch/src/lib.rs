//! The one outbound fetcher.
//!
//! Every HTTP request and every outbound socket the Rust services open goes
//! through this crate; `tests/no_bypass.rs` fails the build's test run when a
//! `reqwest::Client`, `reqwest::get`, a hyper client or a raw
//! `TcpStream::connect` appears anywhere else in the workspace.
//!
//! The caller picks the destination class as a TYPE, so "forgot the guard" is
//! not a state the code can be in:
//!
//! * [`PublicFetcher`] — the URL is untrusted (member-typed, provider-supplied,
//!   taken from a response body or a redirect). Private, loopback, link-local,
//!   CGNAT, metadata, multicast, unspecified and v4-embedding v6 addresses and
//!   bare/LAN names are refused, and the socket connects to exactly the
//!   address that was checked.
//! * [`InternalFetcher`] — the URL is an operator-configured service (a
//!   sidecar, Radarr/Sonarr/Plex/SABnzbd on the LAN, a fixed vendor API). Only
//!   the exact configured origin(s) are reachable; a redirect anywhere else is
//!   refused, except a service's own upgrade from http to https on its host.
//!
//! How the resolve-then-connect gap is closed. reqwest never resolves an
//! IP-literal host, so the literal the URL check saw is the address dialed.
//! For a name, the client's resolver IS the check (`resolve::Pinned`): it
//! looks the name up once, refuses the whole answer if any record is private,
//! and hands hyper only the records it checked, so every connection attempt,
//! happy-eyeballs fallbacks included, goes to a checked address. There is no
//! second lookup for an attacker's nameserver to answer differently. A
//! `PublicFetcher` also never uses an environment proxy, which would move name
//! resolution to the proxy.
//!
//! Redirects are never followed by reqwest. [`RequestBuilder::send`] follows
//! them by hand, re-running the class check on every hop, up to the fetcher's
//! cap; or hands the 3xx back when the fetcher was built with
//! `.no_redirects()` (for callers that switch class between hops, like the
//! IPTV panel-then-CDN flow).

pub mod addr;
mod error;
pub mod resolve;
pub mod tcp;
#[cfg(any(test, feature = "test-seams"))]
pub mod test_seams;
#[cfg(test)]
mod tests;
pub mod udp;

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use error::{Blocked, FetchError};
// Never re-export `reqwest` itself: a dependent crate without its own reqwest
// dependency then cannot build a client at all.
pub use reqwest::{Body, Error as TransportError, Method, Response, StatusCode, Url, header};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

/// Redirect hops followed before giving up.
pub const MAX_REDIRECTS: usize = 5;

/// `scheme://host:port`, the unit an [`InternalFetcher`] is pinned to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

impl Origin {
    /// The origin of an http(s) URL; `None` for any other scheme or no host.
    pub fn of(url: &Url) -> Option<Origin> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        Some(Origin {
            scheme: url.scheme().to_string(),
            host: url.host_str()?.trim_end_matches('.').to_ascii_lowercase(),
            port: url.port_or_known_default()?,
        })
    }

    /// The origin of a configured base URL string.
    pub fn parse(base: &str) -> Option<Origin> {
        Origin::of(&Url::parse(base.trim()).ok()?)
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}://{}:{}", self.scheme, self.host, self.port)
    }
}

/// The check a URL must pass before a request for it is sent. Decided from
/// the URL alone: no DNS, no socket.
#[derive(Clone)]
enum Class {
    Public,
    Internal(Arc<Vec<Origin>>),
}

impl Class {
    fn check(&self, url: &Url) -> Result<(), FetchError> {
        match self {
            Class::Public => check_public_url(url),
            Class::Internal(origins) => {
                if !matches!(url.scheme(), "http" | "https") {
                    return Err(Blocked::Scheme.into());
                }
                let origin = Origin::of(url).ok_or(Blocked::NoHost)?;
                if origins.contains(&origin) {
                    Ok(())
                } else {
                    Err(Blocked::OffOrigin(origin.to_string()).into())
                }
            }
        }
    }
}

/// The URL half of the public check: http(s) only, and the host is neither a
/// private IP literal (in any spelling the URL parser accepts: decimal, octal,
/// hex, short forms, bracketed v6) nor a bare/LAN name. A name that passes is
/// still checked again, by address, when the connection is made.
pub fn check_public_url(url: &Url) -> Result<(), FetchError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Blocked::Scheme.into());
    }
    let Some(host) = url.host_str() else {
        return Err(Blocked::NoHost.into());
    };
    // host_str keeps IPv6 bracketed; the literal parse needs it bare.
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let port = url.port_or_known_default().unwrap_or(80);
    // The parser has already canonicalised 0x7f.1 / 017700000001 / 2130706433
    // to a dotted quad, so one parse covers every spelling. A zone id
    // (`[fe80::1%25eth0]`) does not parse as a URL at all.
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return if addr::is_private_ip(ip) && !seam_exempt(ip, Some(port)) {
            Err(Blocked::PrivateAddress(bare.to_string()).into())
        } else {
            Ok(())
        };
    }
    if addr::is_internal_hostname(bare) {
        return Err(Blocked::InternalName(bare.to_string()).into());
    }
    Ok(())
}

#[cfg(any(test, feature = "test-seams"))]
pub(crate) fn seam_exempt(ip: IpAddr, port: Option<u16>) -> bool {
    test_seams::exempt(ip, port)
}

#[cfg(not(any(test, feature = "test-seams")))]
pub(crate) fn seam_exempt(_ip: IpAddr, _port: Option<u16>) -> bool {
    false
}

struct Core {
    client: reqwest::Client,
    /// Put on each request by `send`, never on the client: reqwest refills a
    /// client's default headers on every hop, stripped credentials included.
    default_headers: HeaderMap,
    /// `None`: hand a 3xx back to the caller. `Some(n)`: follow up to n hops.
    redirects: Option<usize>,
    /// The whole-request budget, shared by every redirect hop.
    timeout: Option<Duration>,
}

/// Options both classes share. Everything a call site used to set on a
/// `reqwest::ClientBuilder`.
#[derive(Default)]
struct Options {
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    unread_timeout: Option<Duration>,
    user_agent: Option<String>,
    default_headers: Option<HeaderMap>,
    no_redirects: bool,
    max_redirects: Option<usize>,
}

impl Options {
    fn client(&self) -> reqwest::ClientBuilder {
        // Redirects are always ours: reqwest must never chase one unchecked.
        let mut b = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if let Some(t) = self.timeout {
            b = b.timeout(t);
        }
        if let Some(t) = self.connect_timeout {
            b = b.connect_timeout(t);
        }
        #[cfg(target_os = "linux")]
        if let Some(t) = self.unread_timeout {
            b = b.tcp_user_timeout(t);
        }
        if let Some(ua) = &self.user_agent {
            b = b.user_agent(ua);
        }
        b
    }

    fn core(&self, client: reqwest::ClientBuilder) -> Result<Arc<Core>, FetchError> {
        Ok(Arc::new(Core {
            client: client.build().map_err(FetchError::from)?,
            default_headers: self.default_headers.clone().unwrap_or_default(),
            redirects: (!self.no_redirects).then_some(self.max_redirects.unwrap_or(MAX_REDIRECTS)),
            timeout: self.timeout,
        }))
    }
}

macro_rules! builder_options {
    ($t:ty) => {
        impl $t {
            /// Whole-request budget (connect, every redirect hop, the body).
            pub fn timeout(mut self, t: Duration) -> Self {
                self.opts.timeout = Some(t);
                self
            }
            pub fn connect_timeout(mut self, t: Duration) -> Self {
                self.opts.connect_timeout = Some(t);
                self
            }
            /// How long the peer may leave sent bytes unread before Linux drops
            /// the connection (reqwest's default: 30 seconds). Raise it for a
            /// body the peer reads only when its turn comes.
            pub fn unread_timeout(mut self, t: Duration) -> Self {
                self.opts.unread_timeout = Some(t);
                self
            }
            pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
                self.opts.user_agent = Some(ua.into());
                self
            }
            pub fn default_headers(mut self, h: HeaderMap) -> Self {
                self.opts.default_headers = Some(h);
                self
            }
            /// Hand a 3xx back to the caller instead of following it. The
            /// caller's next hop goes through a fetcher again, so it is
            /// checked like any other request.
            pub fn no_redirects(mut self) -> Self {
                self.opts.no_redirects = true;
                self
            }
            /// Follow at most `n` checked hops (default [`MAX_REDIRECTS`]).
            pub fn max_redirects(mut self, n: usize) -> Self {
                self.opts.max_redirects = Some(n);
                self
            }
        }
    };
}

macro_rules! verbs {
    ($t:ty) => {
        impl $t {
            pub fn get(&self, url: impl AsRef<str>) -> RequestBuilder {
                self.request(Method::GET, url)
            }
            pub fn post(&self, url: impl AsRef<str>) -> RequestBuilder {
                self.request(Method::POST, url)
            }
            pub fn put(&self, url: impl AsRef<str>) -> RequestBuilder {
                self.request(Method::PUT, url)
            }
            pub fn patch(&self, url: impl AsRef<str>) -> RequestBuilder {
                self.request(Method::PATCH, url)
            }
            pub fn delete(&self, url: impl AsRef<str>) -> RequestBuilder {
                self.request(Method::DELETE, url)
            }
            pub fn head(&self, url: impl AsRef<str>) -> RequestBuilder {
                self.request(Method::HEAD, url)
            }
        }
    };
}

// ── Public ──────────────────────────────────────────────────────────────

/// Fetches untrusted URLs. See the crate docs.
#[derive(Clone)]
pub struct PublicFetcher {
    core: Arc<Core>,
}

#[derive(Default)]
pub struct PublicBuilder {
    opts: Options,
    lookup: Option<Arc<dyn resolve::Lookup>>,
}

builder_options!(PublicBuilder);
verbs!(PublicFetcher);

impl PublicBuilder {
    /// A scripted resolver in place of the system one. Test seam only.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn resolver_for_tests(mut self, lookup: Arc<dyn resolve::Lookup>) -> Self {
        self.lookup = Some(lookup);
        self
    }

    pub fn build(self) -> Result<PublicFetcher, FetchError> {
        let lookup = self.lookup.unwrap_or_else(|| Arc::new(resolve::System));
        let client = self
            .opts
            .client()
            // A proxy would resolve the name itself, out of reach of the pin.
            .no_proxy()
            .dns_resolver(Arc::new(resolve::Pinned::new(lookup)));
        Ok(PublicFetcher {
            core: self.opts.core(client)?,
        })
    }
}

impl PublicFetcher {
    pub fn builder() -> PublicBuilder {
        PublicBuilder::default()
    }

    pub fn request(&self, method: Method, url: impl AsRef<str>) -> RequestBuilder {
        RequestBuilder {
            inner: open(&self.core.client, method, url.as_ref()),
            class: Class::Public,
            core: self.core.clone(),
        }
    }
}

// ── Internal ────────────────────────────────────────────────────────────

/// Fetches operator-configured origins and nothing else. See the crate docs.
#[derive(Clone)]
pub struct InternalFetcher {
    core: Arc<Core>,
    origins: Arc<Vec<Origin>>,
}

#[derive(Default)]
pub struct InternalBuilder {
    opts: Options,
    origins: Vec<Origin>,
}

builder_options!(InternalBuilder);
verbs!(InternalFetcher);

impl InternalBuilder {
    /// Allow the origin of this configured base URL. One that does not parse
    /// as http(s) adds nothing, so requests to it are refused.
    pub fn origin(mut self, base: &str) -> Self {
        self.origins.extend(Origin::parse(base));
        self
    }

    pub fn origins<'a>(mut self, bases: impl IntoIterator<Item = &'a str>) -> Self {
        self.origins
            .extend(bases.into_iter().filter_map(Origin::parse));
        self
    }

    pub fn build(self) -> Result<InternalFetcher, FetchError> {
        Ok(InternalFetcher {
            core: self.opts.core(self.opts.client())?,
            origins: Arc::new(self.origins),
        })
    }
}

impl InternalFetcher {
    /// With no `.origin(..)` the fetcher reaches nothing until
    /// [`InternalFetcher::for_origin`] scopes it.
    pub fn builder() -> InternalBuilder {
        InternalBuilder::default()
    }

    /// The same connection pool and settings, pinned to exactly the origin of
    /// `base`. `base` must be the CONFIGURED service URL, never the URL about
    /// to be requested.
    pub fn for_origin(&self, base: &str) -> InternalFetcher {
        self.for_origins([base])
    }

    pub fn for_origins<'a>(&self, bases: impl IntoIterator<Item = &'a str>) -> InternalFetcher {
        InternalFetcher {
            core: self.core.clone(),
            origins: Arc::new(bases.into_iter().filter_map(Origin::parse).collect()),
        }
    }

    /// Whether `url` is on one of this fetcher's origins.
    pub fn allows(&self, url: &Url) -> bool {
        Origin::of(url).is_some_and(|o| self.origins.contains(&o))
    }

    pub fn request(&self, method: Method, url: impl AsRef<str>) -> RequestBuilder {
        RequestBuilder {
            inner: open(&self.core.client, method, url.as_ref()),
            class: Class::Internal(self.origins.clone()),
            core: self.core.clone(),
        }
    }
}

// ── Requests ────────────────────────────────────────────────────────────

/// A request bound to its fetcher's class. Mirrors the parts of
/// `reqwest::RequestBuilder` the services use; [`RequestBuilder::send`] is
/// where the class check and the redirect loop run.
#[must_use = "a request does nothing until sent"]
pub struct RequestBuilder {
    /// A URL that never became a request is reported by `send`.
    inner: Result<reqwest::RequestBuilder, FetchError>,
    class: Class,
    core: Arc<Core>,
}

fn open(
    client: &reqwest::Client,
    method: Method,
    url: &str,
) -> Result<reqwest::RequestBuilder, FetchError> {
    let url = Url::parse(url).map_err(|_| FetchError::bad_url())?;
    // reqwest reports a scheme it cannot fetch as a build error; it is a
    // refusal like any other.
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Blocked::Scheme.into());
    }
    Ok(client.request(method, url))
}

impl RequestBuilder {
    fn map(mut self, f: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder) -> Self {
        self.inner = self.inner.map(f);
        self
    }

    pub fn header<K, V>(self, key: K, value: V) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        self.map(|r| r.header(key, value))
    }

    pub fn headers(self, headers: HeaderMap) -> Self {
        self.map(|r| r.headers(headers))
    }

    pub fn bearer_auth(self, token: impl std::fmt::Display) -> Self {
        self.map(|r| r.bearer_auth(token))
    }

    pub fn basic_auth(
        self,
        username: impl std::fmt::Display,
        password: Option<impl std::fmt::Display>,
    ) -> Self {
        self.map(|r| r.basic_auth(username, password))
    }

    pub fn query<T: serde::Serialize + ?Sized>(self, query: &T) -> Self {
        self.map(|r| r.query(query))
    }

    pub fn json<T: serde::Serialize + ?Sized>(self, json: &T) -> Self {
        self.map(|r| r.json(json))
    }

    pub fn form<T: serde::Serialize + ?Sized>(self, form: &T) -> Self {
        self.map(|r| r.form(form))
    }

    pub fn body(self, body: impl Into<Body>) -> Self {
        self.map(|r| r.body(body))
    }

    /// Whole-request budget for this call, overriding the fetcher's.
    pub fn timeout(self, t: Duration) -> Self {
        self.map(|r| r.timeout(t))
    }

    /// The request as it would be sent, for tests that inspect it.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn build(self) -> Result<reqwest::Request, FetchError> {
        self.inner?.build().map_err(FetchError::from)
    }

    /// Check the URL, send, and follow redirects by hand, re-checking every
    /// hop. The response streams: nothing here buffers the body.
    pub async fn send(self) -> Result<Response, FetchError> {
        let (client, req) = self.inner?.build_split();
        let mut req = req.map_err(FetchError::from)?;
        add_missing(req.headers_mut(), &self.core.default_headers);
        let deadline = req
            .timeout()
            .copied()
            .or(self.core.timeout)
            .map(|t| Instant::now() + t);
        let mut hops = 0;
        self.class.check(req.url())?;
        loop {
            let Some(max) = self.core.redirects else {
                return client.execute(req).await.map_err(FetchError::from);
            };
            // A streaming body cannot be replayed; its 3xx goes back as is.
            let replay = req.try_clone();
            let res = client.execute(req).await.map_err(FetchError::from)?;
            let status = res.status().as_u16();
            if !matches!(status, 301 | 302 | 303 | 307 | 308) {
                return Ok(res);
            }
            let (Some(location), Some(mut next)) = (
                res.headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok()),
                replay,
            ) else {
                return Ok(res);
            };
            if hops >= max {
                return Err(FetchError::too_many_redirects(max));
            }
            hops += 1;
            let target = res
                .url()
                .join(location)
                .map_err(|_| FetchError::bad_redirect())?;
            // Refuse before touching the request: an Internal fetch never
            // leaves its service, a Public one never lands on a private host.
            let same_service = match self.class {
                Class::Public => false,
                Class::Internal(_) => same_service(res.url(), &target),
            };
            if !same_service {
                self.class.check(&target).map_err(|e| match e.blocked() {
                    Some(Blocked::OffOrigin(to)) => Blocked::RedirectOffOrigin {
                        from: Origin::of(res.url()).map_or_else(String::new, |o| o.to_string()),
                        to: to.clone(),
                    }
                    .into(),
                    _ => e,
                })?;
            }
            retarget(&mut next, target, same_service);
            let rewrite = status == 303 && next.method() != Method::HEAD
                || matches!(status, 301 | 302) && next.method() == Method::POST;
            if rewrite {
                *next.method_mut() = Method::GET;
                *next.body_mut() = None;
                for h in [
                    header::CONTENT_TYPE,
                    header::CONTENT_LENGTH,
                    header::CONTENT_ENCODING,
                    header::TRANSFER_ENCODING,
                ] {
                    next.headers_mut().remove(h);
                }
            }
            if let Some(deadline) = deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(FetchError::timeout());
                }
                *next.timeout_mut() = Some(left);
            }
            req = next;
        }
    }
}

/// The fetcher's defaults, wherever the request does not name the header itself.
fn add_missing(headers: &mut HeaderMap, defaults: &HeaderMap) {
    for name in defaults.keys() {
        if !headers.contains_key(name) {
            for value in defaults.get_all(name) {
                headers.append(name, value.clone());
            }
        }
    }
}

/// Whether a configured service that answered at `from` is still the one at
/// `to`: the same origin, or its own http-to-https upgrade (the same host name,
/// whose certificate then has to match). The upgrade keeps the credentials: the
/// service has just been sent them in the clear.
fn same_service(from: &Url, to: &Url) -> bool {
    match (Origin::of(from), Origin::of(to)) {
        (Some(a), Some(b)) => {
            a == b || (a.host == b.host && a.scheme == "http" && b.scheme == "https")
        }
        _ => false,
    }
}

/// Aim `req` at a redirect's target, with its credentials only if that is the
/// service they are for.
fn retarget(req: &mut reqwest::Request, target: Url, same_service: bool) {
    let same = same_service || Origin::of(&target) == Origin::of(req.url());
    *req.url_mut() = target;
    if !same {
        strip_credentials(req.headers_mut());
    }
}

/// Credentials never follow a redirect to another origin.
fn strip_credentials(headers: &mut HeaderMap) {
    for h in [
        header::AUTHORIZATION,
        header::COOKIE,
        header::PROXY_AUTHORIZATION,
        header::WWW_AUTHENTICATE,
    ] {
        headers.remove(h);
    }
    let named: Vec<HeaderName> = headers
        .iter()
        .filter(|(name, value)| {
            let n = name.as_str();
            value.is_sensitive()
                || n.contains("token")
                || n.contains("api-key")
                || n.contains("secret")
        })
        .map(|(name, _)| name.clone())
        .collect();
    for h in named {
        headers.remove(h);
    }
}

/// Read a body up to `cap` bytes: the declared length is a cheap early
/// reject, the streamed counter is the bound a lying or absent
/// Content-Length cannot get past.
pub async fn read_capped(mut res: Response, cap: usize) -> Result<Vec<u8>, FetchError> {
    if res.content_length().is_some_and(|n| n > cap as u64) {
        return Err(FetchError::too_large(cap));
    }
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(FetchError::from)? {
        if body.len() + chunk.len() > cap {
            return Err(FetchError::too_large(cap));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
