//! A recording served as one ranged resource. A recording made in parts is
//! the parts end to end: the byte range is mapped onto them and each is
//! streamed from disk in turn, so nothing is concatenated on disk or held in
//! memory. A recording made before parts is its single file.

use std::io::SeekFrom;
use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::journal;
use crate::api::error;

const CHUNK: usize = 64 * 1024;

/// The play route's byte-range rule (shared with the trailer route): None
/// serves the whole file, Err is a 416.
pub(crate) fn parse_range(h: Option<&str>, size: u64) -> Option<Result<(u64, u64), ()>> {
    let (a, b) = h?.trim().strip_prefix("bytes=")?.split_once('-')?;
    let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
    // `bytes=-` and anything else malformed: ignore the header (RFC 9110 14.2).
    if !digits(a) || !digits(b) || (a.is_empty() && b.is_empty()) {
        return None;
    }
    let n = |s: &str| i128::from(s.parse::<u64>().unwrap_or(u64::MAX));
    let size = i128::from(size);
    let (start, end) = if a.is_empty() {
        // Suffix: the LAST n bytes; larger than the file means all of it.
        ((size - n(b)).max(0), size - 1)
    } else {
        // A last-byte-pos past EOF means "to the end".
        let end = if b.is_empty() {
            size - 1
        } else {
            n(b).min(size - 1)
        };
        (n(a), end)
    };
    if start > end || start >= size {
        return Some(Err(()));
    }
    Some(Ok((start as u64, end as u64)))
}

/// The files that make up the recording at `path` and how many bytes of each
/// play: a directory's non-empty parts in order (a torn trailing TS packet
/// left off), or the one file.
pub(super) async fn pieces(path: &str) -> Option<Vec<(PathBuf, u64, u64)>> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    if meta.is_file() {
        return Some(vec![(PathBuf::from(path), 0, meta.len())]);
    }
    let dir = PathBuf::from(path);
    // Directory listing and a first-byte read per part: off the runtime.
    tokio::task::spawn_blocking(move || {
        // A part shared with the recording before or after on the channel
        // (a capture handed over) plays only this recording's share.
        let shares = journal::shares(&journal::read(&dir));
        journal::list_parts(&dir)
            .into_iter()
            .map(|p| {
                let (offset, len) = journal::share(&p, &shares);
                (p.path, offset, len)
            })
            .filter(|(_, _, len)| *len > 0)
            .collect::<Vec<_>>()
    })
    .await
    .ok()
    .filter(|p| !p.is_empty())
}

/// Bytes `[start, start + len)` of the pieces laid end to end.
fn stream(pieces: Vec<(PathBuf, u64, u64)>, start: u64, len: u64) -> Body {
    struct State {
        pieces: std::vec::IntoIter<(PathBuf, u64, u64)>,
        /// Bytes still to skip before the range starts.
        skip: u64,
        /// Bytes still to send.
        left: u64,
        open: Option<(tokio::fs::File, u64)>,
    }
    let state = State {
        pieces: pieces.into_iter(),
        skip: start,
        left: len,
        open: None,
    };
    Body::from_stream(futures_util::stream::unfold(state, |mut st| async move {
        loop {
            if st.left == 0 {
                return None;
            }
            if st.open.is_none() {
                let (path, offset, size) = st.pieces.next()?;
                if st.skip >= size {
                    st.skip -= size;
                    continue;
                }
                let opened = open_at(&path, offset + st.skip).await;
                let file = match opened {
                    Ok(f) => f,
                    Err(e) => return Some((Err(e), st)),
                };
                st.open = Some((file, size - st.skip));
                st.skip = 0;
            }
            let (file, in_piece) = st.open.as_mut().expect("opened above");
            let want = CHUNK.min((*in_piece).min(st.left) as usize);
            let mut buf = vec![0u8; want];
            match file.read(&mut buf).await {
                // Shorter on disk than when it was listed: the response was
                // promised more than there is. Fail it rather than pad.
                Ok(0) => {
                    let e = std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "recording part is shorter than listed",
                    );
                    return Some((Err(e), st));
                }
                Ok(n) => {
                    buf.truncate(n);
                    *in_piece -= n as u64;
                    st.left -= n as u64;
                    if *in_piece == 0 {
                        st.open = None;
                    }
                    return Some((Ok(Bytes::from(buf)), st));
                }
                Err(e) => return Some((Err(e), st)),
            }
        }
    }))
}

async fn open_at(path: &Path, offset: u64) -> std::io::Result<tokio::fs::File> {
    let mut f = tokio::fs::File::open(path).await?;
    if offset > 0 {
        f.seek(SeekFrom::Start(offset)).await?;
    }
    Ok(f)
}

/// Serve the recording at `path` (a directory of parts, or a single file).
pub(crate) async fn serve(path: &str, range: Option<&str>) -> Response {
    let Some(pieces) = pieces(path).await else {
        return error(StatusCode::NOT_FOUND, "file_missing").into_response();
    };
    let size: u64 = pieces.iter().map(|(_, _, len)| len).sum();
    let base = [
        (header::CONTENT_TYPE, "video/mp2t".to_string()),
        (header::ACCEPT_RANGES, "bytes".to_string()),
    ];
    match parse_range(range, size) {
        None => (
            StatusCode::OK,
            base,
            [(header::CONTENT_LENGTH, size.to_string())],
            stream(pieces, 0, size),
        )
            .into_response(),
        Some(Err(())) => (
            StatusCode::RANGE_NOT_SATISFIABLE,
            base,
            [(header::CONTENT_RANGE, format!("bytes */{size}"))],
        )
            .into_response(),
        Some(Ok((start, end))) => {
            let len = end - start + 1;
            (
                StatusCode::PARTIAL_CONTENT,
                base,
                [
                    (header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}")),
                    (header::CONTENT_LENGTH, len.to_string()),
                ],
                stream(pieces, start, len),
            )
                .into_response()
        }
    }
}
