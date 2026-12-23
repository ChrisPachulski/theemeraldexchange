//! One error for every outbound request. It answers the questions call sites
//! asked of `reqwest::Error` (`is_timeout`, `is_connect`, `without_url`) so a
//! site's error mapping reads the same after the move to the fetcher.

use std::fmt;

/// Why the fetcher refused a destination. `Display` never carries a path or
/// query: those hold provider passwords and stream tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// Not http(s).
    Scheme,
    NoHost,
    /// An IP literal in a refused range.
    PrivateAddress(String),
    /// A bare or LAN-suffixed name.
    InternalName(String),
    /// A name with at least one refused record.
    ResolvesPrivate {
        host: String,
        ip: std::net::IpAddr,
    },
    DnsFailed {
        host: String,
        error: String,
    },
    NoRecords(String),
    /// An Internal fetch aimed outside its configured origins.
    OffOrigin(String),
    /// A configured service answered with a redirect to another origin.
    RedirectOffOrigin {
        from: String,
        to: String,
    },
}

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Blocked::Scheme => f.write_str("url must be http(s)"),
            Blocked::NoHost => f.write_str("blocked url with no host"),
            Blocked::PrivateAddress(h) => write!(f, "blocked private/reserved address: {h}"),
            Blocked::InternalName(h) => write!(f, "blocked internal hostname: {h}"),
            Blocked::ResolvesPrivate { host, ip } => {
                write!(f, "host {host} resolves to private/reserved address {ip}")
            }
            Blocked::DnsFailed { host, error } => {
                write!(f, "dns resolution failed for {host}: {error}")
            }
            Blocked::NoRecords(h) => write!(f, "dns resolution returned no records for {h}"),
            Blocked::OffOrigin(o) => {
                write!(f, "blocked request outside the configured origin: {o}")
            }
            Blocked::RedirectOffOrigin { from, to } => write!(
                f,
                "{from} redirects to {to}, which is not followed; configure {to} directly if that is the service's real address"
            ),
        }
    }
}

impl std::error::Error for Blocked {}

#[derive(Debug)]
enum Kind {
    Blocked(Blocked),
    BadUrl,
    BadRedirect,
    TooManyRedirects(usize),
    Timeout,
    TooLarge(usize),
    Io(std::io::Error),
    Transport(reqwest::Error),
}

#[derive(Debug)]
pub struct FetchError {
    kind: Kind,
}

impl FetchError {
    pub(crate) fn bad_url() -> Self {
        FetchError { kind: Kind::BadUrl }
    }
    pub(crate) fn bad_redirect() -> Self {
        FetchError {
            kind: Kind::BadRedirect,
        }
    }
    pub(crate) fn too_many_redirects(max: usize) -> Self {
        FetchError {
            kind: Kind::TooManyRedirects(max),
        }
    }
    pub(crate) fn timeout() -> Self {
        FetchError {
            kind: Kind::Timeout,
        }
    }
    pub(crate) fn too_large(cap: usize) -> Self {
        FetchError {
            kind: Kind::TooLarge(cap),
        }
    }
    pub(crate) fn io(e: std::io::Error) -> Self {
        FetchError { kind: Kind::Io(e) }
    }

    /// The destination was refused (by the URL check, the connect-time
    /// address check, or the origin pin), as opposed to failing to answer.
    pub fn is_blocked(&self) -> bool {
        matches!(self.kind, Kind::Blocked(_))
    }

    pub fn blocked(&self) -> Option<&Blocked> {
        match &self.kind {
            Kind::Blocked(b) => Some(b),
            _ => None,
        }
    }

    pub fn is_bad_redirect(&self) -> bool {
        matches!(self.kind, Kind::BadRedirect)
    }

    pub fn is_too_many_redirects(&self) -> bool {
        matches!(self.kind, Kind::TooManyRedirects(_))
    }

    pub fn is_too_large(&self) -> bool {
        matches!(self.kind, Kind::TooLarge(_))
    }

    pub fn is_timeout(&self) -> bool {
        match &self.kind {
            Kind::Timeout => true,
            Kind::Io(e) => e.kind() == std::io::ErrorKind::TimedOut,
            Kind::Transport(e) => e.is_timeout(),
            _ => false,
        }
    }

    pub fn is_connect(&self) -> bool {
        match &self.kind {
            Kind::Io(_) => true,
            Kind::Transport(e) => e.is_connect(),
            _ => false,
        }
    }

    /// Drop the URL from a transport error's message (it can carry a key or a
    /// stream token). The fetcher's own refusals never carry one.
    pub fn without_url(self) -> Self {
        match self.kind {
            Kind::Transport(e) => FetchError {
                kind: Kind::Transport(e.without_url()),
            },
            kind => FetchError { kind },
        }
    }
}

impl From<Blocked> for FetchError {
    fn from(b: Blocked) -> Self {
        FetchError {
            kind: Kind::Blocked(b),
        }
    }
}

impl From<reqwest::Error> for FetchError {
    fn from(e: reqwest::Error) -> Self {
        // A refusal from the connect-time resolver arrives wrapped in
        // reqwest's connect error; surface it as the refusal it is.
        let mut src: Option<&(dyn std::error::Error + 'static)> = Some(&e);
        while let Some(s) = src {
            if let Some(b) = s.downcast_ref::<Blocked>() {
                return b.clone().into();
            }
            src = s.source();
        }
        FetchError {
            kind: Kind::Transport(e),
        }
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            Kind::Blocked(b) => b.fmt(f),
            Kind::BadUrl => f.write_str("invalid url"),
            Kind::BadRedirect => f.write_str("bad redirect target"),
            Kind::TooManyRedirects(max) => write!(f, "too many redirects (>{max})"),
            Kind::Timeout => f.write_str("operation timed out"),
            Kind::TooLarge(cap) => write!(f, "body exceeds {cap} byte limit"),
            Kind::Io(e) => e.fmt(f),
            Kind::Transport(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FetchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            // Transparent over reqwest: a site that walks the chain to build
            // its message sees what it saw before.
            Kind::Transport(e) => e.source(),
            Kind::Io(e) => e.source(),
            _ => None,
        }
    }
}
