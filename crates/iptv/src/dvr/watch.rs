//! An antenna recording as something a player can show. On disk it is the
//! broadcast itself (MPEG-2 or interlaced pictures, AC-3 sound), which no
//! browser and few phones play, so watching one encodes it: H.264 and AAC in an
//! HLS playlist that lists the whole recording from the start, so every part of
//! it can be sought to.
//!
//! Nothing is encoded until somebody watches, and only around where they are:
//! ffmpeg is fed no further than [`AHEAD`] segments past the one asked for last,
//! segments further than [`BEHIND`] back are removed, and after [`IDLE`] without
//! a request it all goes. At most [`MAX_PLAYERS`] recordings are encoded at once.
//!
//! The playlist is computed, not written by ffmpeg: the timestamps of the
//! recorded parts give its length. A seek starts ffmpeg again at that segment.
//! Each part is a stretch of its own behind a discontinuity, so air time that is
//! missing between two of them is skipped.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use media_core::launch::{self, Tool};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::time::{Instant, interval, timeout};
use tokio_util::sync::CancellationToken;

use super::journal::TS_PACKET;
use super::playback;
use super::provider::packet_pts;
use crate::api::error;

/// Seconds of a segment.
const SEGMENT: f64 = 6.0;
/// A last segment shorter than this is left out: it may have no picture.
const SHORTEST: f64 = 1.0;
const AHEAD: usize = 8;
const BEHIND: usize = 10;
const IDLE: Duration = Duration::from_secs(60);
/// Paused or closed: a playing viewer asks every few seconds. Its place goes to
/// the next one who wants it.
const QUIET: Duration = Duration::from_secs(20);
pub(crate) const MAX_PLAYERS: usize = 2;
/// Pictures at most this high: two of these beside everything else a small
/// server does.
const MAX_HEIGHT: u64 = 720;
/// A request waits this long for its segment.
const SEGMENT_WAIT: Duration = Duration::from_secs(14);
/// A segment this close to what is being made is waited for, not sought to.
const NEAR: usize = 3;
/// Reading starts this far before a segment, so a key picture is behind it.
const LEAD: f64 = 5.0;
/// 33 bits of a 90 kHz clock.
const WRAP: f64 = (1u64 << 33) as f64 / 90_000.0;
/// ffmpeg counts a stream that begins this close to the wrap from below zero.
const NEAR_WRAP: f64 = 60.0;
/// How much of a part is read to find a picture's timestamp.
const LOOK: u64 = TS_PACKET * 8_192;

/// One recorded part: where it is and when it plays.
#[derive(Clone, Debug, PartialEq)]
struct Piece {
    path: PathBuf,
    offset: u64,
    len: u64,
    /// The first picture's timestamp, as recorded.
    first: f64,
    secs: f64,
    /// Its first segment and how many it has.
    segment: usize,
    segments: usize,
}

fn segments_of(secs: f64) -> usize {
    let whole = (secs / SEGMENT).floor();
    let rest = secs - whole * SEGMENT;
    (whole as usize + usize::from(rest >= SHORTEST)).max(1)
}

/// The timestamps of the pictures that start in `[at, at + LOOK)` of a piece.
fn pictures(f: &mut std::fs::File, offset: u64, len: u64, at: u64) -> Vec<f64> {
    let mut buf = Vec::new();
    let most = LOOK.min(len.saturating_sub(at));
    let read = f
        .seek(SeekFrom::Start(offset + at))
        .and_then(|_| f.by_ref().take(most).read_to_end(&mut buf));
    if read.is_err() {
        return Vec::new();
    }
    buf.chunks_exact(TS_PACKET as usize)
        .filter(|p| is_picture(p))
        .filter_map(packet_pts)
        .collect()
}

/// The packet's payload starts like a video PES (`packet_pts` checks the rest).
fn is_picture(p: &[u8]) -> bool {
    let skip = if p[3] & 0x20 != 0 {
        1 + p[4] as usize
    } else {
        0
    };
    p.get(4 + skip + 3)
        .is_some_and(|id| matches!(id, 0xE0..=0xEF))
}

/// `pts` on a clock that started at `first` and may have wrapped since.
fn since(first: f64, pts: f64) -> f64 {
    let d = pts - first;
    if d < -WRAP / 2.0 { d + WRAP } else { d }
}

/// The parts that hold pictures, on one row of segments.
fn timeline(parts: Vec<(PathBuf, u64, u64)>) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    for (path, offset, len) in parts {
        let Ok(mut f) = std::fs::File::open(&path) else {
            continue;
        };
        let len = len - len % TS_PACKET;
        let Some(first) = pictures(&mut f, offset, len, 0)
            .into_iter()
            .reduce(f64::min)
        else {
            continue;
        };
        let secs = pictures(&mut f, offset, len, len.saturating_sub(LOOK))
            .into_iter()
            .map(|p| since(first, p))
            .fold(0.0, f64::max);
        out.push(Piece {
            path,
            offset,
            len,
            first,
            secs,
            segment: out.last().map_or(0, |p| p.segment + p.segments),
            segments: segments_of(secs),
        });
    }
    out
}

/// Where to read `piece` from so that a decoder shows `secs` into it: the
/// offset, and the timestamp (as recorded) of the first picture from there.
fn seek(piece: &Piece, secs: f64) -> (u64, f64) {
    let mut best = (0, piece.first);
    let want = secs - LEAD;
    let Ok(mut f) = std::fs::File::open(&piece.path) else {
        return best;
    };
    // [lo, hi) windows of the part that can still hold the place.
    let (mut lo, mut hi) = (0, piece.len / LOOK + 1);
    while want > 0.0 && lo < hi {
        let mid = lo + (hi - lo) / 2;
        let found = pictures(&mut f, piece.offset, piece.len, mid * LOOK);
        match found.first() {
            Some(pts) if since(piece.first, *pts) <= want => {
                best = (mid * LOOK, *pts);
                lo = mid + 1;
            }
            _ => hi = mid,
        }
    }
    best
}

fn playlist(pieces: &[Piece], query: &str) -> String {
    let mut out = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n",
        SEGMENT + SHORTEST
    );
    for p in pieces {
        if p.segment > 0 {
            out.push_str("#EXT-X-DISCONTINUITY\n");
        }
        for n in 0..p.segments {
            let rest = p.secs - n as f64 * SEGMENT;
            out.push_str(&format!(
                "#EXTINF:{:.3},\n{}.ts?{query}\n",
                rest.clamp(0.1, SEGMENT),
                p.segment + n
            ));
        }
    }
    out.push_str("#EXT-X-ENDLIST\n");
    out
}

/// How a recording is encoded; the same knobs as a re-encoded live channel.
#[derive(Clone, Debug)]
pub(crate) struct Encoder {
    pub ffmpeg: PathBuf,
    pub preset: String,
    pub threads: u64,
    pub max_height: u64,
}

/// The stretch of a part one ffmpeg makes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Cut {
    /// The broadcast's own time of the first picture wanted.
    from: f64,
    /// How long it is.
    secs: f64,
    /// Seconds into the part.
    at: f64,
    /// The segment it starts.
    number: usize,
    /// See [`NEAR_WRAP`].
    below_zero: bool,
}

impl Cut {
    /// `piece` from its `skip`th segment on, read from a place whose first
    /// picture is stamped `pts`.
    fn new(piece: &Piece, skip: usize, pts: f64) -> Cut {
        let at = skip as f64 * SEGMENT;
        Cut {
            from: pts + at - since(piece.first, pts),
            // Not a frame past the last segment: it would take the number of the
            // next part's first.
            secs: (piece.segments - skip) as f64 * SEGMENT - 0.01,
            at,
            number: piece.segment + skip,
            below_zero: pts >= WRAP - NEAR_WRAP,
        }
    }
}

impl Encoder {
    /// See [`Cut`].
    pub(crate) fn args(&self, cut: &Cut, dir: &Path) -> Vec<String> {
        let s = String::from;
        let mut a: Vec<String> = [
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostats",
            // The input is a pipe from this process: ffmpeg opens no socket.
            "-protocol_whitelist",
            "file,pipe",
            "-fflags",
            "+discardcorrupt+genpts",
            "-copyts",
        ]
        .map(s)
        .into();
        if cut.below_zero {
            a.extend([s("-itsoffset"), format!("{WRAP:.6}")]);
        }
        a.extend(
            [
                "-f", "mpegts", "-i", "pipe:0", "-map", "0:v:0", "-map", "0:a:0?",
            ]
            .map(s),
        );
        // Decoded and dropped up to there.
        a.extend([s("-ss"), format!("{:.3}", cut.from)]);
        a.extend([s("-t"), format!("{:.3}", cut.secs)]);
        a.push(s("-vf"));
        // A steady rate holds the last picture where air time is missing inside a
        // part, so the segments keep their numbers.
        a.push(format!(
            "bwdif=mode=send_frame:deint=interlaced,fps=30000/1001,scale=-2:min({}\\,ih),format=yuv420p",
            self.max_height.min(MAX_HEIGHT)
        ));
        a.extend(["-fps_mode", "vfr", "-c:v", "libx264", "-preset"].map(s));
        a.push(self.preset.clone());
        a.extend(["-crf", "22", "-maxrate", "8000k", "-bufsize", "12000k"].map(s));
        // A key picture at each segment's start and nowhere else.
        a.extend(["-g", "100000", "-sc_threshold", "0", "-force_key_frames"].map(s));
        a.push(format!("expr:gte(t,n_forced*{SEGMENT})"));
        a.extend([s("-threads"), self.threads.to_string()]);
        a.extend(["-c:a", "aac", "-ac", "2", "-b:a", "160k"].map(s));
        a.extend(["-af", "aresample=async=1", "-output_ts_offset"].map(s));
        a.push(format!("{:.3}", cut.at));
        a.extend(["-max_muxing_queue_size", "1024", "-f", "hls"].map(s));
        // Every key picture ends a segment.
        a.extend(["-hls_time", "1", "-hls_list_size", "2"].map(s));
        a.extend(["-hls_flags", "temp_file", "-start_number"].map(s));
        a.push(cut.number.to_string());
        a.push(s("-hls_segment_filename"));
        a.push(dir.join("%d.ts").to_string_lossy().into_owned());
        a.push(dir.join("made.m3u8").to_string_lossy().into_owned());
        a
    }
}

/// An encoder's arguments, for the launch-argument tests.
pub(crate) fn fuzz_args() -> Vec<String> {
    let encoder = Encoder {
        ffmpeg: "ffmpeg".into(),
        preset: "veryfast".into(),
        threads: 2,
        max_height: 1080,
    };
    let cut = Cut {
        from: 90_000.5,
        secs: 60.0,
        at: 18.0,
        number: 3,
        below_zero: true,
    };
    encoder.args(&cut, Path::new("/dvr/.watching/01J"))
}

struct State {
    /// The segment asked for last, and when.
    wanted: usize,
    asked: Instant,
    run: Option<Run>,
}

#[derive(Clone)]
struct Run {
    first: usize,
    stop: CancellationToken,
    /// Cancelled once its ffmpeg is gone.
    ended: CancellationToken,
}

struct Player {
    dir: PathBuf,
    pieces: Vec<Piece>,
    encoder: Encoder,
    state: Mutex<State>,
    /// One seek at a time.
    turn: tokio::sync::Mutex<()>,
    /// Its place was given to somebody else.
    out: CancellationToken,
}

impl Player {
    fn total(&self) -> usize {
        self.pieces.last().map_or(0, |p| p.segment + p.segments)
    }

    fn file(&self, n: usize) -> PathBuf {
        self.dir.join(format!("{n}.ts"))
    }

    fn wanted(&self) -> usize {
        self.state.lock().unwrap().wanted
    }

    fn run(&self) -> Option<Run> {
        self.state.lock().unwrap().run.clone()
    }

    fn running(&self) -> bool {
        self.run().is_some_and(|r| !r.ended.is_cancelled())
    }

    /// Have segment `n` made: by the run under way when it is about to get
    /// there, else by a new one that begins with it.
    async fn aim(self: &Arc<Self>, n: usize) {
        let _turn = self.turn.lock().await;
        if self.file(n).is_file() {
            return;
        }
        if let Some(r) = self.run() {
            let newest = numbers(&self.dir)
                .into_iter()
                .filter(|x| *x >= r.first)
                .max();
            let next = newest.map_or(r.first, |x| x + 1);
            if !r.ended.is_cancelled() && (next..=next + NEAR).contains(&n) {
                return;
            }
            r.stop.cancel();
            r.ended.cancelled().await;
        }
        for old in numbers(&self.dir) {
            let _ = std::fs::remove_file(self.file(old));
        }
        let run = Run {
            first: n,
            stop: CancellationToken::new(),
            ended: CancellationToken::new(),
        };
        self.state.lock().unwrap().run = Some(run.clone());
        tokio::spawn(self.clone().make(run));
    }

    /// From the run's first segment to the end of the recording, part by part.
    async fn make(self: Arc<Self>, run: Run) {
        let _ended = run.ended.drop_guard();
        for piece in &self.pieces {
            if piece.segment + piece.segments <= run.first {
                continue;
            }
            let skip = run.first.saturating_sub(piece.segment);
            if let Err(e) = self.encode(piece, skip, &run.stop).await {
                tracing::warn!(error = %e, "encoding a recording failed");
                return;
            }
            if run.stop.is_cancelled() {
                return;
            }
        }
    }

    /// Encode `piece` from its `skip`th segment to its end, no faster than it
    /// is watched.
    async fn encode(
        &self,
        piece: &Piece,
        skip: usize,
        stop: &CancellationToken,
    ) -> std::io::Result<()> {
        let p = piece.clone();
        let (offset, pts) = tokio::task::spawn_blocking(move || seek(&p, skip as f64 * SEGMENT))
            .await
            .map_err(std::io::Error::other)?;
        let first = piece.segment + skip;
        let args = self.encoder.args(&Cut::new(piece, skip, pts), &self.dir);
        let mut child = launch::command(Tool::Ffmpeg, &self.encoder.ffmpeg, &args)?
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                // Read to its end or ffmpeg blocks; a damaged broadcast says a lot.
                let mut lines = BufReader::new(stderr).lines();
                let mut said = 0;
                while let Ok(Some(line)) = lines.next_line().await {
                    if said < 3 {
                        tracing::info!(line, "recording ffmpeg stderr");
                    }
                    said += 1;
                }
            });
        }
        let stdin = child.stdin.take().expect("piped");
        let fed = tokio::select! {
            r = self.feed(piece, offset, first, stdin) => Some(r),
            _ = stop.cancelled() => None,
        };
        let status = match fed {
            Some(Ok(())) => tokio::select! {
                s = child.wait() => Some(s?),
                _ = stop.cancelled() => None,
            },
            Some(Err(e)) => {
                let _ = child.kill().await;
                return Err(e);
            }
            None => None,
        };
        match status {
            Some(s) if !s.success() => Err(std::io::Error::other(s.to_string())),
            Some(_) => Ok(()),
            None => child.kill().await,
        }
    }

    /// The part's bytes from `offset` on, held back while the encoder is far
    /// enough ahead of the viewer.
    async fn feed(
        &self,
        piece: &Piece,
        offset: u64,
        first: usize,
        mut stdin: tokio::process::ChildStdin,
    ) -> std::io::Result<()> {
        let mut f = tokio::fs::File::open(&piece.path).await?;
        f.seek(SeekFrom::Start(piece.offset + offset)).await?;
        let mut f = f.take(piece.len - offset);
        let mut buf = vec![0u8; 256 * 1024];
        let mut look = interval(Duration::from_millis(250));
        loop {
            let wanted = self.wanted();
            let made = numbers(&self.dir);
            for old in made.iter().filter(|n| **n + BEHIND < wanted) {
                let _ = std::fs::remove_file(self.file(*old));
            }
            if made.iter().any(|n| *n >= first && *n > wanted + AHEAD) {
                look.tick().await;
                continue;
            }
            let n = f.read(&mut buf).await?;
            // Its end, or ffmpeg's own: the exit says which.
            if n == 0 || stdin.write_all(&buf[..n]).await.is_err() {
                return Ok(());
            }
        }
    }

    fn quiet(&self) -> Duration {
        self.state.lock().unwrap().asked.elapsed()
    }

    /// Resolves once nobody has asked for anything for [`IDLE`], or somebody
    /// else has its place.
    async fn over(&self) {
        let mut look = interval(IDLE / 4);
        while self.quiet() < IDLE && !self.out.is_cancelled() {
            tokio::select! {
                _ = look.tick() => {}
                _ = self.out.cancelled() => {}
            }
        }
    }

    /// Segment `n` once it is whole (ffmpeg renames it into place), or None when
    /// it did not come in time.
    async fn segment(&self, n: usize) -> Option<Vec<u8>> {
        let mut look = interval(Duration::from_millis(50));
        let wait = async {
            loop {
                look.tick().await;
                // Asked first: a run may end just after it made the segment.
                let running = self.running();
                if let Ok(bytes) = tokio::fs::read(self.file(n)).await {
                    return Some(bytes);
                }
                if !running {
                    return None;
                }
            }
        };
        timeout(SEGMENT_WAIT, wait).await.ok().flatten()
    }
}

/// The segments finished in `dir`.
fn numbers(dir: &Path) -> Vec<usize> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".ts")?.parse().ok())
        .collect()
}

type Key = (String, String);

/// The recordings being watched, by recording and viewer.
#[derive(Clone)]
pub(crate) struct Players {
    root: PathBuf,
    encoder: Encoder,
    players: Arc<Mutex<HashMap<Key, Arc<Player>>>>,
}

/// A name that is safe in a path: a recording's id, a viewer from the grant.
fn plain(name: &str) -> bool {
    (1..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

impl Players {
    /// `dvr_dir`: a recording is on a disk, so what is made of it can be too.
    /// What a killed service left there goes.
    pub fn new(dvr_dir: &Path, encoder: Encoder) -> Players {
        let root = dvr_dir.join(".watching");
        let _ = std::fs::remove_dir_all(&root);
        Players {
            root,
            encoder,
            players: Arc::default(),
        }
    }

    /// Another recording can be encoded now.
    pub fn free(&self) -> bool {
        let players = self.players.lock().unwrap();
        players.len() < MAX_PLAYERS || players.values().any(|p| p.quiet() >= QUIET)
    }

    async fn player(&self, id: &str, viewer: &str, path: &str) -> Result<Arc<Player>, Response> {
        let key = (id.to_string(), viewer.to_string());
        if let Some(p) = self.players.lock().unwrap().get(&key) {
            return Ok(p.clone());
        }
        let missing = || error(StatusCode::NOT_FOUND, "file_missing").into_response();
        let parts = playback::pieces(path).await.ok_or_else(missing)?;
        let pieces = tokio::task::spawn_blocking(move || timeline(parts))
            .await
            .unwrap_or_default();
        if pieces.is_empty() {
            return Err(missing());
        }
        let player = Arc::new(Player {
            dir: self.root.join(ulid::Ulid::generate().to_string()),
            pieces,
            encoder: self.encoder.clone(),
            state: Mutex::new(State {
                wanted: 0,
                asked: Instant::now(),
                run: None,
            }),
            turn: tokio::sync::Mutex::default(),
            out: CancellationToken::new(),
        });
        {
            let mut players = self.players.lock().unwrap();
            if let Some(p) = players.get(&key) {
                return Ok(p.clone());
            }
            if players.len() >= MAX_PLAYERS {
                let quiet = players.iter().max_by_key(|(_, p)| p.quiet());
                let Some(k) = quiet
                    .filter(|(_, p)| p.quiet() >= QUIET)
                    .map(|(k, _)| k.clone())
                else {
                    return Err(busy());
                };
                if let Some(p) = players.remove(&k) {
                    p.out.cancel();
                }
            }
            if let Err(e) = std::fs::create_dir_all(&player.dir) {
                tracing::error!(error = %e, "no place to play a recording from");
                return Err(
                    error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error").into_response()
                );
            }
            players.insert(key.clone(), player.clone());
        }
        let (all, me) = (Arc::downgrade(&self.players), player.clone());
        tokio::spawn(async move {
            me.over().await;
            let _turn = me.turn.lock().await;
            if let Some(r) = me.run() {
                r.stop.cancel();
                r.ended.cancelled().await;
            }
            if let Some(all) = all.upgrade() {
                let mut all = all.lock().unwrap();
                if all.get(&key).is_some_and(|p| Arc::ptr_eq(p, &me)) {
                    all.remove(&key);
                }
            }
            let _ = tokio::fs::remove_dir_all(&me.dir).await;
        });
        Ok(player)
    }

    /// `file` of a recording's playlist: `index.m3u8`, or a segment. `query` is
    /// what each segment's URL carries.
    pub async fn serve(
        &self,
        id: &str,
        viewer: &str,
        path: &str,
        file: &str,
        query: &str,
    ) -> Response {
        let not_found = || error(StatusCode::NOT_FOUND, "not_found").into_response();
        let segment = file
            .strip_suffix(".ts")
            .and_then(|n| n.parse::<usize>().ok());
        if !plain(id) || !plain(viewer) || (file != "index.m3u8" && segment.is_none()) {
            return not_found();
        }
        let player = match self.player(id, viewer, path).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        let headers = |mime| {
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "private, no-store"),
            ]
        };
        let Some(n) = segment else {
            player.state.lock().unwrap().asked = Instant::now();
            let list = playlist(&player.pieces, query);
            return (headers("application/vnd.apple.mpegurl"), list).into_response();
        };
        if n >= player.total() {
            return not_found();
        }
        {
            let mut st = player.state.lock().unwrap();
            (st.wanted, st.asked) = (n, Instant::now());
        }
        player.aim(n).await;
        match player.segment(n).await {
            Some(bytes) => (headers("video/mp2t"), bytes).into_response(),
            None => error(StatusCode::SERVICE_UNAVAILABLE, "segment_not_ready").into_response(),
        }
    }
}

pub(crate) fn busy() -> Response {
    error(StatusCode::SERVICE_UNAVAILABLE, "recording_players_busy").into_response()
}

#[cfg(test)]
mod tests;
