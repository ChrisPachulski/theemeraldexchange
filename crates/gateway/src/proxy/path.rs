//! The one decode of a proxied path, and the allow-list match.
//!
//! The services' router matches literal segments on the raw path and decodes
//! captures afterwards; the gateway used to gate on text of its own. Here the
//! path is split on `/`, each segment is percent-decoded once, and the result
//! is matched against the service's own route table. What is forwarded is
//! that same decoded form encoded again, so the service cannot read it any
//! other way. A segment that could be read two ways (empty, a dot segment,
//! an encoded slash, backslash or control character, or an escape left over
//! after decoding) matches nothing.

use axum::http::Method;
use emerald_contracts::routes::match_path;

use super::policy::Guarded;
use super::{decode_uri_component, encode_uri_component};

/// Why a request names no route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unroutable {
    /// A broken escape or invalid UTF-8.
    Malformed,
    /// Not in the service's table (or readable two ways).
    NoRoute,
}

/// A request for one route of a service's table. Only [`resolve`] makes one.
#[derive(Debug)]
pub struct Target<Id: 'static> {
    id: Id,
    method: Method,
    captures: Vec<(&'static str, String)>,
    path: String,
}

impl<Id: Guarded> Target<Id> {
    pub fn id(&self) -> Id {
        self.id
    }

    pub fn method(&self) -> &Method {
        &self.method
    }

    /// The canonical path: what the gates saw, encoded once.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// A decoded capture of the route's pattern; empty when it has none.
    pub fn capture(&self, name: &str) -> &str {
        self.captures
            .iter()
            .find(|(k, _)| *k == name)
            .map_or("", |(_, v)| v)
    }
}

/// The route of `Id`'s table that `method raw_path` selects.
pub fn resolve<Id: Guarded>(method: &Method, raw_path: &str) -> Result<Target<Id>, Unroutable> {
    let rest = raw_path.strip_prefix('/').ok_or(Unroutable::NoRoute)?;
    let segments: Vec<String> = rest
        .split('/')
        .map(|s| decode_uri_component(s).ok_or(Unroutable::Malformed))
        .collect::<Result<_, _>>()?;
    if segments.iter().any(|s| ambiguous(s)) {
        return Err(Unroutable::NoRoute);
    }
    let (pattern, captures) =
        match_path(Id::TABLE.iter().map(|r| r.path), &segments).ok_or(Unroutable::NoRoute)?;
    let route = Id::TABLE
        .iter()
        .find(|r| r.path == pattern && r.method.serves(method.as_str()))
        .ok_or(Unroutable::NoRoute)?;
    let captures = captures
        .into_iter()
        .map(|(k, v)| (k, v.to_string()))
        .collect();
    let path = segments
        .iter()
        .flat_map(|s| ["/".to_string(), encode_uri_component(s)])
        .collect();
    Ok(Target {
        id: route.id,
        method: method.clone(),
        captures,
        path,
    })
}

/// A decoded segment that some reader on the way could split, drop or decode
/// again.
fn ambiguous(segment: &str) -> bool {
    let escape_left = segment
        .as_bytes()
        .windows(3)
        .any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit());
    matches!(segment, "" | "." | "..")
        || escape_left
        || segment
            .chars()
            .any(|c| matches!(c, '/' | '\\') || c.is_control())
}

#[cfg(test)]
mod tests {
    use emerald_contracts::routes::{IptvRoute, MediaRoute, TranscodeRoute};

    use super::*;

    fn media(path: &str) -> Result<(MediaRoute, String), Unroutable> {
        resolve::<MediaRoute>(&Method::GET, path).map(|t| (t.id(), t.path().to_string()))
    }

    #[test]
    fn every_spelling_of_a_path_is_one_route_and_one_forwarded_path() {
        for spelling in [
            "/api/media/chapters/movie/7",
            "/api/media/chapters/%6dovie/7",
            "/api/media/%63hapters/movie/%37",
            "/%61pi/media/chapters/movi%65/7",
        ] {
            assert_eq!(
                media(spelling),
                Ok((
                    MediaRoute::GetChapters,
                    "/api/media/chapters/movie/7".into()
                )),
                "{spelling}"
            );
        }
    }

    #[test]
    fn a_path_that_can_be_read_two_ways_matches_nothing() {
        for path in [
            "/api/media/movies/",
            "/api/media//movies",
            "//api/media/movies",
            "/api/media/movies/7%2Ffile",
            "/api/media/movies/7%5Cfile",
            "/api/media/movies/%2e%2e",
            "/api/media/movies/..",
            "/api/media/movies/.",
            "/api/media/movies/%00",
            "/api/media/movies/7%0A",
            // Double encoding: `%25 36 64` decodes to `%6d`.
            "/api/media/chapters/%256dovie/7",
            "/api/media/movies/%252e%252e",
            "/api/media",
            "/api/media/",
            "",
        ] {
            assert_eq!(media(path), Err(Unroutable::NoRoute), "{path}");
        }
        for path in [
            "/api/media/movies/%",
            "/api/media/movies/%zz",
            "/api/media/%C3%28",
        ] {
            assert_eq!(media(path), Err(Unroutable::Malformed), "{path}");
        }
    }

    #[test]
    fn captures_are_decoded_once_and_encoded_once() {
        let t = resolve::<IptvRoute>(&Method::DELETE, "/api/iptv/favorites/live/a%20b%3Fc%23d%25")
            .unwrap();
        assert_eq!(t.capture("item_id"), "a b?c#d%");
        assert_eq!(t.path(), "/api/iptv/favorites/live/a%20b%3Fc%23d%25");
        assert_eq!(t.capture("absent"), "");
        // `?` and `#` in a capture cannot start a query or a fragment.
        let url = reqwest::Url::parse(&format!("http://h{}", t.path())).unwrap();
        assert_eq!((url.query(), url.fragment()), (None, None));
        assert_eq!(url.path(), t.path());
    }

    #[test]
    fn the_method_is_part_of_the_route() {
        let at = |m: Method| resolve::<TranscodeRoute>(&m, "/api/transcode/session/s/seek");
        assert_eq!(at(Method::POST).unwrap().id(), TranscodeRoute::SessionSeek);
        // A GET of the same path is a segment named `seek`, as in axum: the
        // literal path wins, and it serves only POST.
        assert_eq!(at(Method::GET).unwrap_err(), Unroutable::NoRoute);
        for m in [
            Method::PATCH,
            Method::OPTIONS,
            Method::TRACE,
            Method::CONNECT,
        ] {
            assert_eq!(at(m).unwrap_err(), Unroutable::NoRoute);
        }
        let head = resolve::<MediaRoute>(&Method::HEAD, "/api/media/stream/movie/7").unwrap();
        assert_eq!(
            (head.id(), head.method()),
            (MediaRoute::StreamFile, &Method::HEAD)
        );
    }

    /// Any raw path that resolves forwards a path that resolves to the same
    /// route and captures, unchanged, and that `reqwest`'s URL parser leaves
    /// alone.
    mod props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn the_forwarded_path_is_a_fixed_point(
                kind in "[a-z]{1,6}|%6dovie|movi%65",
                id in "([ -~]|%[0-9a-fA-F]{2}|é|\u{0}|/){0,8}",
            ) {
                let raw = format!("/api/media/stream/{kind}/{id}");
                if let Ok(t) = resolve::<MediaRoute>(&Method::GET, &raw) {
                    let again = resolve::<MediaRoute>(&Method::GET, t.path()).unwrap();
                    prop_assert_eq!(again.id(), t.id());
                    prop_assert_eq!(again.path(), t.path());
                    prop_assert_eq!(again.capture("id"), t.capture("id"));
                    let url = reqwest::Url::parse(&format!("http://h{}", t.path())).unwrap();
                    prop_assert_eq!(url.path(), t.path());
                }
            }
        }
    }
}
