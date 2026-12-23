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
mod tests;
