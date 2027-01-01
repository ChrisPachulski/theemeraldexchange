//! Proof against throwaway listeners: a second loopback address stands in for
//! public hosts (via the seam), 127.0.0.1 stays private. No live host is used.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::resolve::{Lookup, LookupFuture};

#[cfg(not(target_os = "macos"))]
const PUBLIC_A: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
/// macOS puts only 127.0.0.1 and ::1 on its loopback interface.
#[cfg(target_os = "macos")]
const PUBLIC_A: IpAddr = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
/// Nothing listens here.
const PUBLIC_B: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));
const PRIVATE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// Answers each lookup with the next scripted record set; the last repeats.
struct Script {
    answers: Mutex<VecDeque<Vec<IpAddr>>>,
    lookups: AtomicUsize,
}

impl Script {
    fn new(answers: impl IntoIterator<Item = Vec<IpAddr>>) -> Arc<Self> {
        test_seams::treat_ip_as_public(PUBLIC_A);
        test_seams::treat_ip_as_public(PUBLIC_B);
        Arc::new(Script {
            answers: Mutex::new(answers.into_iter().collect()),
            lookups: AtomicUsize::new(0),
        })
    }
    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
}

impl Lookup for Script {
    fn lookup(&self, _host: String) -> LookupFuture {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let mut q = self.answers.lock().unwrap();
        let ips = if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q.front().cloned().unwrap_or_default()
        };
        Box::pin(async move { Ok(ips) })
    }
}

struct Server {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
    last_request: Arc<Mutex<String>>,
}

impl Server {
    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
    fn request(&self) -> String {
        self.last_request.lock().unwrap().to_ascii_lowercase()
    }
}

/// Serves `reply(path)` once per connection, counting every accept.
async fn serve_on(
    addr: SocketAddr,
    reply: impl Fn(&str) -> String + Send + Sync + 'static,
) -> std::io::Result<Server> {
    let listener = TcpListener::bind(addr).await?;
    let addr = listener.local_addr()?;
    let connections = Arc::new(AtomicUsize::new(0));
    let last_request = Arc::new(Mutex::new(String::new()));
    let (c, l) = (connections.clone(), last_request.clone());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            c.fetch_add(1, Ordering::SeqCst);
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk).await {
                    Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                    _ => break,
                }
            }
            let text = String::from_utf8_lossy(&buf).into_owned();
            let path = text.split(' ').nth(1).unwrap_or("/").to_string();
            *l.lock().unwrap() = text;
            let _ = s.write_all(reply(&path).as_bytes()).await;
            let _ = s.shutdown().await;
        }
    });
    Ok(Server {
        addr,
        connections,
        last_request,
    })
}

async fn serve(ip: IpAddr, reply: impl Fn(&str) -> String + Send + Sync + 'static) -> Server {
    serve_on(SocketAddr::new(ip, 0), reply).await.unwrap()
}

/// Two listeners on ONE port, so an address swap is the only difference
/// between reaching the first and reaching the second.
async fn serve_pair(public: IpAddr, private: IpAddr) -> (Server, Server) {
    for _ in 0..50 {
        let a = serve(public, |_| ok("public")).await;
        let twin = SocketAddr::new(private, a.addr.port());
        if let Ok(b) = serve_on(twin, |_| ok("private")).await {
            return (a, b);
        }
    }
    panic!("no port free on both addresses");
}

fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn redirect(status: u16, to: &str) -> String {
    format!(
        "HTTP/1.1 {status} Moved\r\nlocation: {to}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    )
}

fn public(script: &Arc<Script>) -> PublicFetcher {
    PublicFetcher::builder()
        .timeout(Duration::from_secs(5))
        .resolver_for_tests(script.clone())
        .build()
        .unwrap()
}

fn plain_public() -> PublicFetcher {
    PublicFetcher::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

// ── Pinning ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_rebinding_name_never_reaches_the_private_address() {
    let (good, bad) = serve_pair(PUBLIC_A, PRIVATE).await;
    let script = Script::new([vec![PUBLIC_A], vec![PRIVATE]]);
    let f = public(&script);
    let url = format!("http://rebind.example.com:{}/", good.addr.port());

    // One request = one lookup: there is no second answer to swap in between
    // the check and the connect.
    let res = f.get(&url).send().await.unwrap();
    assert_eq!(res.text().await.unwrap(), "public");
    assert_eq!(script.lookups(), 1);
    assert_eq!((good.connections(), bad.connections()), (1, 0));

    // The next connection sees the private answer and is refused.
    let err = f.get(&url).send().await.unwrap_err();
    assert!(
        matches!(err.blocked(), Some(Blocked::ResolvesPrivate { ip, .. }) if *ip == PRIVATE),
        "{err:?}"
    );
    assert_eq!((good.connections(), bad.connections()), (1, 0));
}

#[tokio::test]
async fn one_private_record_refuses_the_whole_answer() {
    let (good, bad) = serve_pair(PUBLIC_A, PRIVATE).await;
    for answer in [vec![PUBLIC_A, PRIVATE], vec![PRIVATE, PUBLIC_A]] {
        let f = public(&Script::new([answer]));
        let err = f
            .get(format!("http://mixed.example.com:{}/", good.addr.port()))
            .send()
            .await
            .unwrap_err();
        assert!(err.is_blocked(), "{err:?}");
    }
    assert_eq!((good.connections(), bad.connections()), (0, 0));
}

#[tokio::test]
async fn a_fallback_goes_to_the_next_checked_address() {
    let live = serve(PUBLIC_A, |_| ok("fallback")).await;
    // PUBLIC_B has no listener on this port, so the first dial fails.
    let script = Script::new([vec![PUBLIC_B, PUBLIC_A], vec![PRIVATE]]);
    let res = public(&script)
        .get(format!("http://two.example.com:{}/", live.addr.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(res.text().await.unwrap(), "fallback");
    assert_eq!(script.lookups(), 1, "the fallback must not look up again");
}

#[tokio::test]
async fn the_raw_dialer_is_pinned_too() {
    let (good, bad) = serve_pair(PUBLIC_A, PRIVATE).await;
    let port = good.addr.port();
    let script = Script::new([vec![PUBLIC_A], vec![PRIVATE]]);
    let s = tcp::connect_public_with(script.as_ref(), "rebind.example.com", port)
        .await
        .unwrap();
    assert_eq!(s.peer_addr().unwrap().ip(), PUBLIC_A);
    let err = tcp::connect_public_with(script.as_ref(), "rebind.example.com", port)
        .await
        .unwrap_err();
    assert!(err.is_blocked());
    for host in [
        "127.0.0.1",
        "[::1]",
        "::ffff:127.0.0.1",
        "localhost",
        "media-core",
    ] {
        let err = tcp::connect_public(host, port).await.unwrap_err();
        assert!(err.is_blocked(), "{host}: {err:?}");
    }
    // OS-resolver-only spellings are names to us; the resolver's answer is
    // what gets checked.
    for host in ["0x7f.1", "127.1"] {
        assert!(tcp::connect_public(host, port).await.is_err(), "{host}");
    }
    assert_eq!(bad.connections(), 0);
}

#[tokio::test]
async fn an_empty_answer_is_refused() {
    let err = public(&Script::new([vec![]]))
        .get("http://nothing.example.com/")
        .send()
        .await
        .unwrap_err();
    assert!(
        matches!(err.blocked(), Some(Blocked::NoRecords(_))),
        "{err:?}"
    );
}

// ── URL spellings ───────────────────────────────────────────────────────

#[tokio::test]
async fn every_odd_spelling_of_a_private_host_is_refused() {
    let trap = serve(PRIVATE, |_| ok("trap")).await;
    let port = trap.addr.port();
    let f = plain_public();
    for host in [
        "127.0.0.1",
        "127.1",
        "127.0.1",
        "2130706433",
        "017700000001",
        "0177.0.0.1",
        "0x7f000001",
        "0x7f.0.0.1",
        "0X7F.1",
        "127.0.0.1.",
        "%31%32%37.0.0.1",
        "\u{ff11}\u{ff12}\u{ff17}.0.0.1", // fullwidth digits
        "127\u{3002}0\u{3002}0\u{3002}1", // ideographic full stops
        "0",
        "0.0.0.0",
        "169.254.169.254",
        "[::1]",
        "[::]",
        "[0:0:0:0:0:0:0:1]",
        "[::ffff:127.0.0.1]",
        "[::ffff:7f00:1]",
        "[::127.0.0.1]",
        "[64:ff9b::7f00:1]",
        "[2002:7f00:1::]",
        "[fe80::1]",
        "localhost",
        "LOCALHOST",
        "localhost.",
        "foo.localhost",
        "media-core",
        "example.com@127.0.0.1",
        "example.com:80@127.0.0.1",
        "8.8.8.8@localhost",
    ] {
        for scheme in ["http", "HtTp"] {
            let url = format!("{scheme}://{host}:{port}/");
            let err = f.get(&url).send().await.expect_err(&url);
            assert!(err.is_blocked(), "{url}: {err:?}");
        }
    }
    // The backslash is a path separator to the URL parser: the host is the
    // part before it, not whatever follows.
    let url = Url::parse("http://127.0.0.1\\@example.com/").unwrap();
    assert!(check_public_url(&url).is_err());
    // A zone id is not a URL at all; it must fail, never connect.
    for z in ["[fe80::1%25eth0]", "[::1%25lo]", "[::1%lo]"] {
        assert!(f.get(format!("http://{z}:{port}/")).send().await.is_err());
    }
    assert_eq!(trap.connections(), 0);
}

#[tokio::test]
async fn only_http_and_https_are_fetched() {
    for url in [
        "ftp://example.com/",
        "gopher://example.com/",
        "ws://example.com/",
    ] {
        let err = plain_public().get(url).send().await.unwrap_err();
        assert_eq!(err.blocked(), Some(&Blocked::Scheme), "{url}");
    }
    assert!(plain_public().get("not a url").send().await.is_err());
}

// ── Redirects ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_public_fetch_refuses_a_redirect_to_a_private_address() {
    let trap = serve(PRIVATE, |_| ok("trap")).await;
    let port = trap.addr.port();
    for target in [
        format!("http://127.0.0.1:{port}/"),
        format!("http://2130706433:{port}/"),
        format!("http://[::ffff:127.0.0.1]:{port}/"),
        format!("//127.0.0.1:{port}/"),
        format!("http://localhost:{port}/"),
        "file:///etc/passwd".to_string(),
    ] {
        let t = target.clone();
        let hop = serve(PUBLIC_A, move |_| redirect(302, &t)).await;
        let err = public(&Script::new([vec![PUBLIC_A]]))
            .get(format!("http://cdn.example.com:{}/", hop.addr.port()))
            .send()
            .await
            .unwrap_err();
        assert!(err.is_blocked(), "{target}: {err:?}");
        assert_eq!(hop.connections(), 1);
    }
    assert_eq!(trap.connections(), 0);
}

#[tokio::test]
async fn a_public_redirect_to_a_name_that_resolves_private_is_refused() {
    let (hop, bad) = {
        let (tx, rx) = std::sync::mpsc::channel::<u16>();
        let rx = Mutex::new(rx);
        let hop = serve(PUBLIC_A, move |_| {
            let port = rx.lock().unwrap().recv().unwrap();
            redirect(302, &format!("http://second.example.com:{port}/"))
        })
        .await;
        let bad = serve(PRIVATE, |_| ok("private")).await;
        tx.send(bad.addr.port()).unwrap();
        (hop, bad)
    };
    let err = public(&Script::new([vec![PUBLIC_A], vec![PRIVATE]]))
        .get(format!("http://first.example.com:{}/", hop.addr.port()))
        .send()
        .await
        .unwrap_err();
    assert!(err.is_blocked(), "{err:?}");
    assert_eq!((hop.connections(), bad.connections()), (1, 0));
}

#[tokio::test]
async fn an_internal_fetch_cannot_be_redirected_off_its_origin() {
    let other = serve(PRIVATE, |_| ok("other")).await;
    let port = other.addr.port();
    let origin = serve(PRIVATE, move |p| match p {
        "/same" => redirect(302, "/done"),
        "/done" => ok("done"),
        "/name" => redirect(307, &format!("http://localhost:{port}/")),
        _ => redirect(302, &format!("http://127.0.0.1:{port}/")),
    })
    .await;
    let base = format!("http://{}", origin.addr);
    let f = InternalFetcher::builder().origin(&base).build().unwrap();

    for path in ["/off", "/name"] {
        let err = f
            .get(format!("{base}{path}"))
            .bearer_auth("t")
            .send()
            .await
            .unwrap_err();
        assert!(
            matches!(err.blocked(), Some(Blocked::RedirectOffOrigin { from, .. }) if *from == base),
            "{err:?}"
        );
    }
    assert_eq!(other.connections(), 0);
    let res = f.get(format!("{base}/same")).send().await.unwrap();
    assert_eq!(res.text().await.unwrap(), "done");
}

#[tokio::test]
async fn an_internal_fetch_reaches_only_its_exact_origin() {
    let other = serve(PRIVATE, |_| ok("other")).await;
    let port = other.addr.port();
    let f = InternalFetcher::builder()
        .origin("http://127.0.0.1:1")
        .build()
        .unwrap();
    for url in [
        format!("http://127.0.0.1:{port}/"),
        "https://127.0.0.1:1/".to_string(),
        "http://localhost:1/".to_string(),
        format!("http://127.0.0.1:1@127.0.0.1:{port}/"),
    ] {
        let err = f.get(&url).send().await.unwrap_err();
        assert!(
            matches!(err.blocked(), Some(Blocked::OffOrigin(_))),
            "{url}: {err:?}"
        );
    }
    // Unscoped reaches nothing; `for_origin` scopes the same pool.
    let bare = InternalFetcher::builder().build().unwrap();
    let url = format!("http://127.0.0.1:{port}/");
    assert!(bare.get(&url).send().await.unwrap_err().is_blocked());
    assert!(bare.for_origin("not a url").get(&url).send().await.is_err());
    assert_eq!(other.connections(), 0);
    assert!(bare.for_origin(&url).get(&url).send().await.is_ok());
}

#[tokio::test]
async fn redirects_are_capped_and_can_be_handed_back() {
    let looping = serve(PUBLIC_A, |_| redirect(302, "/again")).await;
    let url = format!("http://loop.example.com:{}/", looping.addr.port());
    let script = Script::new([vec![PUBLIC_A]]);
    let err = public(&script).get(&url).send().await.unwrap_err();
    assert!(err.is_too_many_redirects(), "{err:?}");
    assert_eq!(looping.connections(), MAX_REDIRECTS + 1);

    let manual = PublicFetcher::builder()
        .no_redirects()
        .resolver_for_tests(script)
        .build()
        .unwrap();
    assert_eq!(manual.get(&url).send().await.unwrap().status(), 302);
}

#[tokio::test]
async fn credentials_stay_behind_on_a_cross_origin_hop() {
    let dest = serve(PUBLIC_A, |_| ok("ok")).await;
    let to = format!("http://b.example.com:{}/", dest.addr.port());
    let first = serve(PUBLIC_A, move |_| redirect(302, &to)).await;
    public(&Script::new([vec![PUBLIC_A], vec![PUBLIC_A]]))
        .get(format!("http://a.example.com:{}/", first.addr.port()))
        .bearer_auth("sekrit")
        .header("x-api-key", "sekrit")
        .header("cookie", "sekrit")
        .header("range", "bytes=0-1")
        .send()
        .await
        .unwrap();
    assert!(first.request().contains("sekrit"));
    assert!(!dest.request().contains("sekrit"), "{}", dest.request());
    assert!(dest.request().contains("range: bytes=0-1"));
}

/// reqwest fills a client's default headers into any request that lacks them,
/// which would put a stripped credential back on the next hop.
#[tokio::test]
async fn default_credentials_stay_behind_on_a_cross_origin_hop() {
    let dest = serve(PUBLIC_A, |p| match p {
        "/landed" => redirect(302, "/again"),
        _ => ok("landed"),
    })
    .await;
    let to = format!("http://b.example.com:{}/landed", dest.addr.port());
    let first = serve(PUBLIC_A, move |_| redirect(302, &to)).await;
    let mut defaults = HeaderMap::new();
    for name in ["authorization", "cookie", "x-api-key"] {
        defaults.insert(name, HeaderValue::from_static("sekrit"));
    }
    defaults.insert("x-plain", HeaderValue::from_static("kept"));
    PublicFetcher::builder()
        .resolver_for_tests(Script::new([
            vec![PUBLIC_A],
            vec![PUBLIC_A],
            vec![PUBLIC_A],
        ]))
        .default_headers(defaults)
        .build()
        .unwrap()
        .get(format!("http://a.example.com:{}/", first.addr.port()))
        .send()
        .await
        .unwrap();
    assert!(first.request().contains("sekrit"));
    assert!(!dest.request().contains("sekrit"), "{}", dest.request());
    assert!(
        dest.request().contains("x-plain: kept"),
        "{}",
        dest.request()
    );
}

#[tokio::test]
async fn a_303_becomes_a_bodyless_get() {
    let s = serve(PUBLIC_A, |p| match p {
        "/done" => ok("done"),
        _ => redirect(303, "/done"),
    })
    .await;
    public(&Script::new([vec![PUBLIC_A]]))
        .post(format!("http://a.example.com:{}/", s.addr.port()))
        .json("payload")
        .send()
        .await
        .unwrap();
    let last = s.request();
    assert!(last.starts_with("get /done"), "{last}");
    assert!(!last.contains("content-type") && !last.contains("payload"));
}

// ── Caps ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn bodies_are_capped_with_and_without_a_declared_length() {
    let s = serve(PUBLIC_A, |p| match p {
        "/declared" => ok(&"x".repeat(100)),
        _ => format!(
            "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{}",
            "x".repeat(100)
        ),
    })
    .await;
    let f = public(&Script::new([vec![PUBLIC_A]]));
    for path in ["declared", "undeclared"] {
        let url = format!("http://a.example.com:{}/{path}", s.addr.port());
        let res = f.get(&url).send().await.unwrap();
        assert!(read_capped(res, 99).await.unwrap_err().is_too_large());
        let res = f.get(&url).send().await.unwrap();
        assert_eq!(read_capped(res, 100).await.unwrap().len(), 100);
    }
}

#[tokio::test]
async fn the_time_budget_covers_the_whole_redirect_chain() {
    let s = serve(PUBLIC_A, |_| {
        std::thread::sleep(Duration::from_millis(150));
        redirect(302, "/again")
    })
    .await;
    let started = Instant::now();
    let err = public(&Script::new([vec![PUBLIC_A]]))
        .get(format!("http://slow.example.com:{}/", s.addr.port()))
        .timeout(Duration::from_millis(250))
        .send()
        .await
        .unwrap_err();
    assert!(err.is_timeout(), "{err:?}");
    assert!(started.elapsed() < Duration::from_millis(600));
}

/// Post a body to a peer that takes the connection and reads only after eight
/// seconds, as media-core does with a recording that waits its turn.
#[cfg(target_os = "linux")]
async fn post_to_a_late_reader(allowed: Duration) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const BODY: u64 = 32 << 20;
    let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", peer.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut conn, _) = peer.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(8)).await;
        let _ = tokio::io::copy(&mut (&mut conn).take(BODY), &mut tokio::io::sink()).await;
        let _ = conn
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
            .await;
    });
    let f = InternalFetcher::builder()
        .origin(&base)
        .unread_timeout(allowed)
        .build()
        .unwrap();
    f.post(&base)
        .body(vec![0u8; BODY as usize])
        .send()
        .await
        .is_ok()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_body_left_unread_survives_as_long_as_it_is_allowed_to() {
    let (short, long) = tokio::join!(
        post_to_a_late_reader(Duration::from_secs(1)),
        post_to_a_late_reader(Duration::from_secs(60)),
    );
    assert_eq!((short, long), (false, true));
}

/// `SONARR_URL=http://host` behind a proxy that sends http to https works on
/// main (reqwest follows it), so it has to keep working.
#[tokio::test]
async fn a_services_own_upgrade_to_https_is_followed_with_its_key() {
    // Hangs up on the handshake.
    let tls = TcpListener::bind((PRIVATE, 0)).await.unwrap();
    let port = tls.local_addr().unwrap().port();
    let dialed = tokio::spawn(async move { tls.accept().await.is_ok() });
    let origin = serve(PRIVATE, move |_| {
        redirect(301, &format!("https://127.0.0.1:{port}/api"))
    })
    .await;
    let base = format!("http://{}", origin.addr);
    let f = InternalFetcher::builder().origin(&base).build().unwrap();
    let err = f.get(&base).send().await.unwrap_err();
    assert!(err.blocked().is_none(), "{err:?}");
    assert!(dialed.await.unwrap(), "https was dialed");

    let url = |s: &str| Url::parse(s).unwrap();
    for (from, to, same) in [
        ("http://nas:8989/a", "https://nas:9898/a", true),
        ("http://nas/", "https://NAS./x", true),
        ("https://nas/", "http://nas/", false),
        ("http://nas/", "https://nas.example/", false),
        ("http://nas:1/", "http://nas:2/", false),
        ("https://nas:1/", "https://nas:2/", false),
    ] {
        assert_eq!(same_service(&url(from), &url(to)), same, "{from} -> {to}");
        let mut req = reqwest::Request::new(Method::GET, url(from));
        req.headers_mut()
            .insert("x-api-key", HeaderValue::from_static("k"));
        retarget(&mut req, url(to), same);
        assert_eq!(req.headers().contains_key("x-api-key"), same, "{to}");
    }
}
