//! Raw outbound sockets (the ffmpeg egress proxy's upstream leg), with the
//! same rule as HTTP: connect to the address that was checked.

use std::net::{IpAddr, SocketAddr};

use tokio::net::TcpStream;

use crate::error::{Blocked, FetchError};
use crate::resolve::{self, Lookup};
use crate::{addr, seam_exempt};

/// Dial an UNTRUSTED `host:port`. An IP literal is checked as written; a name
/// is resolved once, refused if any record is private, and dialed at the
/// checked addresses in order.
pub async fn connect_public(host: &str, port: u16) -> Result<TcpStream, FetchError> {
    connect_public_with(&resolve::System, host, port).await
}

pub(crate) async fn connect_public_with(
    lookup: &dyn Lookup,
    host: &str,
    port: u16,
) -> Result<TcpStream, FetchError> {
    let bare = host.trim_matches(['[', ']']);
    let ips = match bare.parse::<IpAddr>() {
        Ok(ip) if addr::is_private_ip(ip) && !seam_exempt(ip, Some(port)) => {
            return Err(Blocked::PrivateAddress(bare.to_string()).into());
        }
        Ok(ip) => vec![ip],
        Err(_) => resolve::checked(lookup, bare).await?,
    };
    let mut last = None;
    for ip in ips {
        match TcpStream::connect(SocketAddr::new(ip, port)).await {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(FetchError::io(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no address to connect to")
    })))
}

/// Dial an operator-configured `host:port` (the provider panel named in the
/// service's own config). Never pass a host that came from a request, a
/// playlist or a redirect.
pub async fn connect_configured(host: &str, port: u16) -> Result<TcpStream, FetchError> {
    TcpStream::connect((host.trim_matches(['[', ']']), port))
        .await
        .map_err(FetchError::io)
}
