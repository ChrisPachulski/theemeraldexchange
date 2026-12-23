//! The tests are the tunnel and the neighbours: they connect to their own
//! listeners, which only test files may do (crates/fetch/tests/no_bypass.rs).

use super::*;
use axum::http::HeaderMap;
use axum::routing::get;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What a handler would key a client bucket on.
async fn seen(headers: HeaderMap) -> String {
    CLIENT_ADDRESS_HEADERS
        .iter()
        .map(|n| {
            let all: Vec<_> = headers
                .get_all(n)
                .iter()
                .map(|v| v.to_str().unwrap())
                .collect();
            format!("{n}={}", all.join("|"))
        })
        .collect::<Vec<_>>()
        .join(";")
}

const FORGED: &str = "GET / HTTP/1.1\r\nhost: gateway\r\nconnection: close\r\n\
    CF-Connecting-IP: 198.51.100.7\r\ncf-connecting-ip: 198.51.100.8\r\n\
    True-Client-IP: 198.51.100.9\r\nX-Forwarded-For: 198.51.100.10, 10.0.0.1\r\n\r\n";

async fn exchange(mut stream: impl AsyncReadExt + AsyncWriteExt + Unpin) -> String {
    stream.write_all(FORGED.as_bytes()).await.unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    out.rsplit("\r\n\r\n").next().unwrap().to_string()
}

/// One router served the way main() serves it: as-is on the tunnel
/// socket, through `untrusted` on TCP. The same forged request is
/// believed on the first and stripped bare on the second.
#[tokio::test]
async fn client_address_headers_survive_only_on_the_tunnel_socket() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.sock");
    let app = Router::new().route("/", get(seen));

    let socket = bind(&path).unwrap();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let (on_socket, on_tcp) = (app.clone(), untrusted(app));
    tokio::spawn(async move { axum::serve(socket.listener, on_socket).await.unwrap() });
    tokio::spawn(async move { axum::serve(tcp, on_tcp).await.unwrap() });

    let via_tunnel = exchange(tokio::net::UnixStream::connect(&path).await.unwrap()).await;
    assert_eq!(
        via_tunnel,
        "cf-connecting-ip=198.51.100.7|198.51.100.8;true-client-ip=198.51.100.9;\
         x-forwarded-for=198.51.100.10, 10.0.0.1"
    );
    let via_tcp = exchange(tokio::net::TcpStream::connect(addr).await.unwrap()).await;
    assert_eq!(
        via_tcp,
        "cf-connecting-ip=;true-client-ip=;x-forwarded-for="
    );
}

/// The whole gateway on both listeners, judged by what the limiter does.
/// Device-link start allows 10 a minute per trusted client address.
/// A TCP caller claiming the victim's address neither gets a bucket of
/// its own choosing nor uses up the victim's; the same address arriving
/// on the tunnel socket is limited as that client.
#[tokio::test]
async fn the_real_router_keys_client_buckets_only_from_the_tunnel_socket() {
    let dir = tempfile::tempdir().unwrap();
    let state = crate::testutil::state_in(&dir, &[("TRUST_CLIENT_IP_HEADERS", "1")]).await;
    let app = crate::router(state);
    let path = dir.path().join("gateway.sock");
    let socket = bind(&path).unwrap();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let (on_socket, on_tcp) = (app.clone(), untrusted(app));
    tokio::spawn(async move { axum::serve(socket.listener, on_socket).await.unwrap() });
    tokio::spawn(async move { axum::serve(tcp, on_tcp).await.unwrap() });

    const VICTIM: &str = "203.0.113.77";
    let start = format!(
        "POST /api/auth/device/link/start HTTP/1.1\r\nhost: gateway\r\n\
         connection: close\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\
         cf-connecting-ip: {VICTIM}\r\ntrue-client-ip: {VICTIM}\r\n\r\n{{}}"
    );
    async fn status(mut s: impl AsyncReadExt + AsyncWriteExt + Unpin, req: &str) -> String {
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out[..12].to_string()
    }

    // Twice the per-client allowance over TCP, all under the victim's name.
    for i in 0..20 {
        let s = tokio::net::TcpStream::connect(addr).await.unwrap();
        assert_eq!(status(s, &start).await, "HTTP/1.1 400", "tcp request {i}");
    }
    // The victim, through the tunnel, still has the whole allowance...
    for i in 0..10 {
        let s = tokio::net::UnixStream::connect(&path).await.unwrap();
        assert_eq!(
            status(s, &start).await,
            "HTTP/1.1 400",
            "tunnel request {i}"
        );
    }
    // ...and is limited as one client once it is spent.
    let s = tokio::net::UnixStream::connect(&path).await.unwrap();
    assert_eq!(status(s, &start).await, "HTTP/1.1 429");
    // TCP callers never had a client bucket, so they are not caught by it.
    let s = tokio::net::TcpStream::connect(addr).await.unwrap();
    assert_eq!(status(s, &start).await, "HTTP/1.1 400");
}

#[tokio::test]
async fn bind_replaces_a_stale_socket_and_refuses_anything_else() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.sock");
    let first = bind(&path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o666
    );
    // A recreated gateway: the old file is still there, the old listener
    // may even still be open.
    let second = bind(&path).unwrap();
    assert!(is_same(&path, second.id));
    assert!(!is_same(&path, first.id), "the first gateway must notice");
    tokio::time::timeout(Duration::from_secs(5), first.displaced_checking_every(TICK))
        .await
        .unwrap();

    let file = dir.path().join("not-a-socket");
    std::fs::write(&file, b"keep me").unwrap();
    assert_eq!(
        bind(&file).err().unwrap().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(std::fs::read(&file).unwrap(), b"keep me");
}

const TICK: Duration = Duration::from_millis(10);

#[tokio::test]
async fn displaced_fires_when_the_socket_file_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.sock");
    let socket = bind(&path).unwrap();
    let gone = socket.displaced_checking_every(TICK);
    tokio::pin!(gone);
    assert!(
        tokio::time::timeout(TICK * 20, &mut gone).await.is_err(),
        "fired while the socket was in place"
    );
    std::fs::remove_file(&path).unwrap();
    tokio::time::timeout(Duration::from_secs(5), &mut gone)
        .await
        .unwrap();
}
