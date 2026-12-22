//! Where a request came in decides whether its client-address headers are
//! believed.
//!
//! CF-Connecting-IP, True-Client-IP and X-Forwarded-For are only worth
//! anything when the tunnel wrote them. With TRUST_CLIENT_IP_HEADERS alone
//! that rests on topology: nothing but the tunnel may be able to reach the
//! TCP port. With TUNNEL_SOCKET_PATH it rests on the listener instead: the
//! tunnel sidecar connects to a unix socket in a volume that only it and the
//! gateway mount, and every request on the TCP port loses those headers
//! before anything reads them. A sibling container, the host's loopback
//! publish or a private-access proxy can then reach the TCP port without
//! being able to name a client address.
//!
//! The socket is looked up by path on every connection, so the sidecar holds
//! no reference to this container: a restarted or recreated gateway binds a
//! new socket at the same path and the next request reaches it.

use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::HeaderName;
use axum::middleware::{self, Next};
use axum::response::Response;
use tokio::net::UnixListener;

/// Every header a reader takes a client address from (crates/auth
/// client_address, telemetry's tunnel bucket, the iptv forward).
pub const CLIENT_ADDRESS_HEADERS: [HeaderName; 3] = [
    HeaderName::from_static("cf-connecting-ip"),
    HeaderName::from_static("true-client-ip"),
    HeaderName::from_static("x-forwarded-for"),
];

/// How often the gateway checks that its socket is still the one at the path.
const SOCKET_CHECK_EVERY: Duration = Duration::from_secs(5);

/// `router` for a listener whose peers are not the tunnel: the client-address
/// headers are removed before routing.
pub fn untrusted(router: Router) -> Router {
    Router::new().fallback_service(
        tower::ServiceBuilder::new()
            .layer(middleware::from_fn(strip_client_address))
            .service(router),
    )
}

async fn strip_client_address(mut req: Request, next: Next) -> Response {
    for name in &CLIENT_ADDRESS_HEADERS {
        // remove() drops every value of a repeated header.
        req.headers_mut().remove(name);
    }
    next.run(req).await
}

/// The tunnel's listener and the identity of the socket file it created.
pub struct TunnelSocket {
    pub listener: UnixListener,
    path: PathBuf,
    id: (u64, u64),
}

/// Bind the tunnel socket, replacing the file a previous gateway left behind.
/// The sidecar runs as another uid, so the socket is connectable by anyone
/// who can see it; who can see it is decided by who mounts the volume.
pub fn bind(path: &Path) -> io::Result<TunnelSocket> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if std::os::unix::fs::FileTypeExt::is_socket(&m.file_type()) => {
            std::fs::remove_file(path)?;
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the path exists and is not a socket",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    let m = std::fs::symlink_metadata(path)?;
    Ok(TunnelSocket {
        listener,
        path: path.to_path_buf(),
        id: (m.dev(), m.ino()),
    })
}

impl TunnelSocket {
    /// Resolves when the file at the path is no longer this listener's socket
    /// (the volume was emptied, or another process bound the path). The
    /// listener is then unreachable while /api/health on TCP still answers,
    /// so the caller exits and lets the restart policy bind a fresh one.
    pub fn displaced(&self) -> impl Future<Output = ()> + Send + 'static {
        self.displaced_checking_every(SOCKET_CHECK_EVERY)
    }

    fn displaced_checking_every(
        &self,
        every: Duration,
    ) -> impl Future<Output = ()> + Send + 'static {
        let (path, id) = (self.path.clone(), self.id);
        async move {
            loop {
                tokio::time::sleep(every).await;
                if !is_same(&path, id) {
                    return;
                }
            }
        }
    }
}

fn is_same(path: &Path, id: (u64, u64)) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| (m.dev(), m.ino()) == id)
}

#[cfg(test)]
mod tests {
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
}
