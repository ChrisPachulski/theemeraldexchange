//! The one datagram this workspace sends: a question to a fixed address on the
//! operator's own network (a tuner discovery broadcast), sent only when the
//! operator switched that on.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::Instant;

/// Datagrams looked at in answer to one question: a flood ends the reading.
const MAX_ANSWERS: usize = 256;
const MAX_DATAGRAM: usize = 3074;

/// Send `question` to `to` once and collect what comes back within `wait`, with
/// who sent it. The answers are untrusted bytes. An error (no broadcast route, a
/// bridged container) is the caller's to treat as nobody answering.
pub async fn ask(
    to: SocketAddr,
    question: &[u8],
    wait: Duration,
) -> std::io::Result<Vec<(Vec<u8>, SocketAddr)>> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    sock.set_broadcast(true)?;
    sock.send_to(question, to).await?;
    let mut answers = Vec::new();
    let mut buf = [0u8; MAX_DATAGRAM];
    let deadline = Instant::now() + wait;
    while answers.len() < MAX_ANSWERS
        && let Ok(Ok((n, from))) = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await
    {
        answers.push((buf[..n].to_vec(), from));
    }
    Ok(answers)
}
