//! The live remux index (iptvLiveRemuxMap.ts): (tuned channel, viewer) -> the
//! remux session serving it, so manifest polls share one ffmpeg. Owns the
//! reconnect throttle, dead-feed sibling failover, feed-check redirects, the
//! client-facing media-sequence continuity across session swaps, and the
//! per-session stable segment URLs.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use emerald_contracts::stream_token::StreamKind;
use tokio::time::Instant;

use crate::config::Config;
use crate::playlist;
use crate::remux::Remux;
use crate::remux::tuner::Audio;
use crate::streams::encode_uri_component;

/// A redirected viewer keeps the redirect this long (by then the guide lists
/// the stream's real programmes).
const REDIRECT_TTL: Duration = Duration::from_secs(4 * 3600);
const RECONNECT_BASE: Duration = Duration::from_secs(5);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
/// A session that dies younger than this widens the reconnect backoff.
const FAST_FAIL: Duration = Duration::from_secs(20);
/// A tuner channel's encoder that died young twice is started again this much
/// later.
const TUNER_RETRY: Duration = Duration::from_secs(3);

/// A live entry. `stream_id` is the channel the viewer tuned (constant across
/// a failover); `dialed_stream_id` is the feed actually dialed.
#[derive(Clone, Debug)]
pub struct Entry {
    pub session_id: String,
    pub dir: PathBuf,
    pub manifest_path: PathBuf,
    pub stream_id: String,
    pub dialed_stream_id: String,
    pub sub: String,
    pub started_at: Instant,
    /// What a tuner session does with the sound; None for a provider's.
    pub audio: Option<Audio>,
}

struct Indexed {
    entry: Entry,
    /// segFile -> the URL minted on its first appearance. A segment's URI must
    /// not change across reloads (RFC 8216 6.3.4) or AVPlayer fails -12312.
    seg_urls: HashMap<String, String>,
}

struct Redirect {
    stream_id: String,
    sub: String,
    feed: String,
    expires_at: Instant,
}

/// Client-facing media sequence for one (tuned channel, viewer).
#[derive(Debug)]
pub(crate) struct Continuity {
    /// The session `offset` was computed for; a change is a swap.
    session_id: String,
    offset: i64,
    discontinuity_seq: i64,
    /// Highest client-facing sequence served (-1 = none).
    last_served_max: i64,
    /// Client-facing sequences of the listed segments that follow a
    /// discontinuity (tuner sessions, whose encoder restarts in place).
    seams: Vec<i64>,
}

#[derive(Default)]
struct State {
    index: HashMap<String, Indexed>,
    redirects: HashMap<String, Redirect>,
    last_connect: HashMap<String, Instant>,
    streak: HashMap<String, u32>,
    cont: HashMap<String, Continuity>,
}

/// What one ensure needs: the tuned channel, the ordered candidate feeds
/// (itself first; empty means only itself), and the URL of a feed.
pub struct EnsureOpts<'a> {
    pub stream_id: &'a str,
    pub sub: &'a str,
    pub feeds: &'a [String],
    pub url_for: &'a (dyn Fn(&str) -> String + Sync),
}

pub struct LiveMap {
    pub remux: Remux,
    secret: String,
    seg_ttl: i64,
    st: Mutex<State>,
}

fn key(stream_id: &str, sub: &str) -> String {
    format!("{stream_id}:{sub}")
}

/// Backoff before re-dialing a channel after `streak` consecutive fast
/// failures: 0, then 5, 10, 20 s, capped at 30 s.
pub fn reconnect_delay(streak: u32) -> Duration {
    if streak == 0 {
        return Duration::ZERO;
    }
    RECONNECT_BASE
        .saturating_mul(2u32.saturating_pow(streak - 1))
        .min(RECONNECT_MAX)
}

/// Steady-state segment length (`-hls_time`).
const MIN_TARGET_DURATION: u32 = 2;

/// `^seg_\d{5}\.ts$`
pub(crate) fn is_seg_file(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 12
        && s.starts_with("seg_")
        && s.ends_with(".ts")
        && b[4..9].iter().all(u8::is_ascii_digit)
}

impl LiveMap {
    pub fn new(remux: Remux, config: &Config) -> Self {
        LiveMap {
            remux,
            secret: config.stream_token_secret.clone(),
            seg_ttl: config.iptv_stream_token_ttl_secs as i64,
            st: Mutex::default(),
        }
    }

    /// A segment lookup or the playlist's preflight can be the first to see
    /// an exited child. Account for that exit exactly once under the same lock
    /// that removes the entry, regardless of which request got here first.
    fn active_or_reap(&self, st: &mut State, k: &str, now: Instant) -> Option<Entry> {
        let entry = &st.index.get(k)?.entry;
        if self.remux.is_active(&entry.session_id) {
            return Some(entry.clone());
        }
        if self.remux.is_dead(&entry.dialed_stream_id) {
            // A confirmed placeholder already has its own retry policy.
            st.streak.remove(k);
            st.last_connect.remove(k);
        } else if now.saturating_duration_since(entry.started_at) < FAST_FAIL {
            *st.streak.entry(k.to_string()).or_default() += 1;
        } else {
            st.streak.remove(k);
        }
        st.index.remove(k);
        None
    }

    /// The live entry for (tuned channel, viewer), starting a remux when none
    /// exists or its ffmpeg exited. `Ok(None)` when the channel is in its
    /// reconnect cooldown, the cap deferred the dial, or every candidate feed
    /// is a known dead placeholder (see [`LiveMap::is_offline`]). The caller
    /// must not dial again on None.
    pub fn ensure(&self, o: &EnsureOpts, now: Instant) -> Result<Option<Entry>, String> {
        let k = key(o.stream_id, o.sub);
        let mut st = self.st.lock().unwrap();
        if let Some(entry) = self.active_or_reap(&mut st, &k, now) {
            return Ok(Some(entry));
        }
        let delay = reconnect_delay(st.streak.get(&k).copied().unwrap_or(0));
        if !delay.is_zero()
            && st
                .last_connect
                .get(&k)
                .is_some_and(|t| now.saturating_duration_since(*t) < delay)
        {
            return Ok(None);
        }
        let Some(dial) = self.pick_feed(&mut st, o, now) else {
            return Ok(None);
        };
        let Some(started) = self.remux.start(
            &dial,
            o.sub,
            &(o.url_for)(&dial),
            self.remux.needs_reencode(&dial),
        )?
        else {
            // The cap deferred the dial: nothing was dialed, nothing recorded.
            return Ok(None);
        };
        st.last_connect.insert(k.clone(), now);
        let entry = Entry {
            session_id: started.session_id,
            dir: started.dir,
            manifest_path: started.manifest_path,
            stream_id: o.stream_id.into(),
            dialed_stream_id: dial,
            sub: o.sub.into(),
            started_at: now,
            audio: None,
        };
        st.index.insert(
            k,
            Indexed {
                entry: entry.clone(),
                seg_urls: HashMap::new(),
            },
        );
        Ok(Some(entry))
    }

    /// [`LiveMap::ensure`] for a tuner channel: the encoder reads `hub`. A
    /// frozen session of the same viewer and channel is thawed. No reconnect
    /// backoff, because nothing is dialed here; only an encoder that keeps
    /// dying is held back.
    pub fn ensure_tuner(
        &self,
        stream_id: &str,
        sub: &str,
        hub: &std::sync::Arc<crate::tuner::Hub>,
        audio: Audio,
        now: Instant,
    ) -> Result<Option<Entry>, String> {
        let k = key(stream_id, sub);
        let mut st = self.st.lock().unwrap();
        if let Some(entry) = self.active_or_reap(&mut st, &k, now) {
            if self.remux.resume(&entry.session_id) {
                return Ok(Some(entry));
            }
            st.index.remove(&k);
            self.remux.stop(&entry.session_id, "stale");
        }
        let held_back = st.streak.get(&k).copied().unwrap_or(0) > 1
            && st
                .last_connect
                .get(&k)
                .is_some_and(|t| now.saturating_duration_since(*t) < TUNER_RETRY);
        if held_back {
            return Ok(None);
        }
        let started = self.remux.start_tuner(stream_id, sub, hub, audio)?;
        st.last_connect.insert(k.clone(), now);
        let entry = Entry {
            session_id: started.session_id,
            dir: started.dir,
            manifest_path: started.manifest_path,
            stream_id: stream_id.into(),
            dialed_stream_id: hub.channel.stream_id.to_string(),
            sub: sub.into(),
            started_at: now,
            audio: Some(audio),
        };
        st.index.insert(
            k,
            Indexed {
                entry: entry.clone(),
                seg_urls: HashMap::new(),
            },
        );
        Ok(Some(entry))
    }

    /// The sequence number the client would see on the newest segment of
    /// `text`; -1 when it lists none.
    pub fn newest_sequence(&self, text: &str, stream_id: &str, sub: &str, session: &str) -> i64 {
        let n = text.lines().filter(|l| is_seg_file(l.trim())).count() as i64;
        if n == 0 {
            return -1;
        }
        let offset = self
            .st
            .lock()
            .unwrap()
            .cont
            .get(&key(stream_id, sub))
            .filter(|c| c.session_id == session)
            .map(|c| c.offset);
        // A session never served yet: whatever is asked for, this is news.
        offset.map_or(i64::MAX, |o| local_sequence(text) + o + n - 1)
    }

    /// The first candidate not remembered dead: a live redirect (a check proved
    /// the tuned feed carries another channel), then feeds that have not lately
    /// failed to give video.
    fn pick_feed(&self, st: &mut State, o: &EnsureOpts, now: Instant) -> Option<String> {
        let k = key(o.stream_id, o.sub);
        if st.redirects.get(&k).is_some_and(|r| now >= r.expires_at) {
            st.redirects.remove(&k);
        }
        let own = [o.stream_id.to_string()];
        let feeds = if o.feeds.is_empty() {
            &own[..]
        } else {
            o.feeds
        };
        let redirect = st.redirects.get(&k).map(|r| r.feed.as_str());
        let rest = feeds
            .iter()
            .map(String::as_str)
            .filter(|f| Some(*f) != redirect);
        redirect
            .into_iter()
            .chain(self.remux.healthy_first(rest))
            .find(|f| !self.remux.is_dead(f))
            .map(String::from)
    }

    /// True when every candidate is a known dead placeholder: the channel is
    /// off the air (terminal), not merely warming.
    pub fn is_offline(&self, candidates: &[String]) -> bool {
        !candidates.is_empty() && candidates.iter().all(|c| self.remux.is_dead(c))
    }

    /// The active entry; a stale (ffmpeg-exited) one is dropped.
    pub fn get_active(&self, stream_id: &str, sub: &str) -> Option<Entry> {
        let k = key(stream_id, sub);
        let mut st = self.st.lock().unwrap();
        self.active_or_reap(&mut st, &k, Instant::now())
    }

    /// Drop the entry and stop its session.
    pub fn forget(&self, stream_id: &str, sub: &str, session_id: &str) {
        self.st.lock().unwrap().index.remove(&key(stream_id, sub));
        self.remux.stop(session_id, "forget");
    }

    /// A viewer has one live tuner: stop every other channel of `sub` now so
    /// its provider connection frees, and end redirects for other channels.
    /// Returns the tuned channels it stopped.
    pub fn drop_others(&self, sub: &str, keep: &str) -> Vec<String> {
        let mut st = self.st.lock().unwrap();
        st.redirects
            .retain(|_, r| !(r.sub == sub && r.stream_id != keep));
        let mut gone: Vec<(bool, String)> = st
            .index
            .iter()
            .filter(|(_, ix)| ix.entry.sub == sub && ix.entry.stream_id != keep)
            .map(|(k, ix)| (!self.remux.is_paused(&ix.entry.session_id), k.clone()))
            .collect();
        // Only the channel left last is worth freezing: end older ones first.
        gone.sort();
        let mut stopped = Vec::new();
        for (running, k) in gone {
            // A tuner channel's encoder is frozen for a while instead: the
            // entry stays, so flipping back finds it.
            if running
                && st
                    .index
                    .get(&k)
                    .is_some_and(|ix| self.remux.pause(&ix.entry.session_id))
            {
                continue;
            }
            if let Some(ix) = st.index.remove(&k) {
                self.remux.stop(&ix.entry.session_id, "drop-other");
                stopped.push(ix.entry.stream_id);
            }
        }
        stopped
    }

    /// A feed check proved the tuned stream carries another channel: send this
    /// viewer's tune to `feed` and stop `session_id` if it is still current,
    /// so the next poll dials `feed`.
    pub fn redirect(&self, stream_id: &str, sub: &str, feed: &str, session_id: &str, now: Instant) {
        let k = key(stream_id, sub);
        let mut st = self.st.lock().unwrap();
        st.redirects.insert(
            k.clone(),
            Redirect {
                stream_id: stream_id.into(),
                sub: sub.into(),
                feed: feed.into(),
                expires_at: now + REDIRECT_TTL,
            },
        );
        if st
            .index
            .get(&k)
            .is_some_and(|ix| ix.entry.session_id == session_id)
        {
            st.index.remove(&k);
            self.remux.stop(session_id, "feed-check-switch");
        }
    }

    /// The on-disk manifest rewritten for the client, with this entry's
    /// stable segment URLs.
    pub fn rewrite(&self, text: &str, stream_id: &str, session_id: &str, sub: &str) -> String {
        let mut guard = self.st.lock().unwrap();
        let st = &mut *guard;
        let cache = st
            .index
            .get_mut(&key(stream_id, sub))
            .filter(|ix| ix.entry.session_id == session_id)
            .map(|ix| &mut ix.seg_urls);
        let mut sign = |rid: &str| {
            playlist::sign(
                &self.secret,
                StreamKind::Remux,
                rid,
                sub,
                self.seg_ttl,
                None,
            )
        };
        rewrite_remux_manifest(
            text,
            stream_id,
            session_id,
            sub,
            &mut st.cont,
            cache,
            &mut sign,
        )
    }
}

/// Positions in the playlist (0: its first segment) of the segments that
/// carry an EXT-X-DISCONTINUITY, the file's opening one left out.
fn seams(text: &str) -> Vec<i64> {
    let (mut n, mut tagged, mut out) = (0, false, Vec::new());
    for l in text.lines().map(str::trim) {
        if l == "#EXT-X-DISCONTINUITY" {
            tagged = true;
        } else if is_seg_file(l) {
            if std::mem::take(&mut tagged) && l != "seg_00000.ts" {
                out.push(n);
            }
            n += 1;
        }
    }
    out
}

/// The file's own EXT-X-MEDIA-SEQUENCE.
fn local_sequence(text: &str) -> i64 {
    text.lines()
        .find_map(|l| {
            let d = l.strip_prefix("#EXT-X-MEDIA-SEQUENCE:")?;
            let end = d.find(|c: char| !c.is_ascii_digit()).unwrap_or(d.len());
            d[..end].parse().ok()
        })
        .unwrap_or(0)
}

/// Rewrite ffmpeg's playlist: segment lines become tokenised `/remux/seg`
/// URLs, the meaningless pre-first-segment discontinuity (AVPlayer freezes on
/// it) is dropped, and MEDIA-SEQUENCE stays monotonic across session swaps
/// with a DISCONTINUITY-SEQUENCE bump per swap. Steady state is unchanged.
pub(crate) fn rewrite_remux_manifest(
    text: &str,
    stream_id: &str,
    session_id: &str,
    sub: &str,
    conts: &mut HashMap<String, Continuity>,
    mut cache: Option<&mut HashMap<String, String>>,
    sign: &mut dyn FnMut(&str) -> String,
) -> String {
    let local_seq = local_sequence(text);
    let cont = conts
        .entry(key(stream_id, sub))
        .or_insert_with(|| Continuity {
            session_id: session_id.into(),
            offset: 0,
            discontinuity_seq: 0,
            last_served_max: -1,
            seams: Vec::new(),
        });
    if cont.session_id != session_id {
        // A swap: continue just past the highest sequence already served.
        cont.offset = (cont.last_served_max + 1 - local_seq).max(0);
        cont.discontinuity_seq += 1;
        cont.session_id = session_id.into();
    }
    let first = local_seq + cont.offset;
    if crate::tuner::is_tuner_stream(stream_id) {
        for n in seams(text) {
            let seq = first + n;
            if seq > cont.last_served_max && !cont.seams.contains(&seq) {
                cont.seams.push(seq);
            }
        }
        // RFC 8216 6.2.2: a tag that leaves the window is counted instead. The
        // loop below also leaves one out in front of the first segment.
        let before = cont.seams.len();
        cont.seams.retain(|s| *s > first);
        // The very first segment of a session starts no new sequence.
        cont.discontinuity_seq += (before - cont.seams.len()) as i64;
    }
    let disc = cont.discontinuity_seq;

    let mut seen_segment = false;
    let mut seq_emitted = false;
    let mut seg_count = 0i64;
    let mut out: Vec<String> = Vec::new();
    let mut present = Vec::new();
    let mut emit_seq = |out: &mut Vec<String>| {
        if !seq_emitted {
            out.push(format!("#EXT-X-MEDIA-SEQUENCE:{first}"));
            if disc > 0 {
                out.push(format!("#EXT-X-DISCONTINUITY-SEQUENCE:{disc}"));
            }
            seq_emitted = true;
        }
    };
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if !seen_segment && line.trim() == "#EXT-X-DISCONTINUITY" {
            continue;
        }
        // The opening segments are shorter than the rest, but a player reads
        // its distance from the live edge off this and it must not change.
        if let Some(d) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            let d = d.trim().parse().unwrap_or(0u32).max(MIN_TARGET_DURATION);
            out.push(format!("#EXT-X-TARGETDURATION:{d}"));
            continue;
        }
        if line.starts_with("#EXT-X-MEDIA-SEQUENCE:") {
            emit_seq(&mut out);
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            out.push(line.into());
            continue;
        }
        let seg = line
            .trim()
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("");
        if !is_seg_file(seg) {
            out.push(line.into());
            continue;
        }
        if !seen_segment && (first > 0 || disc > 0) {
            emit_seq(&mut out);
        }
        seen_segment = true;
        seg_count += 1;
        present.push(seg.to_string());
        let cached = cache.as_ref().and_then(|c| c.get(seg).cloned());
        let url = cached.unwrap_or_else(|| {
            let token = sign(&format!("{session_id}/{seg}"));
            let url = format!(
                "/api/iptv/stream/live/{stream_id}/remux/seg?t={}",
                encode_uri_component(&token)
            );
            if let Some(c) = cache.as_mut() {
                c.insert(seg.to_string(), url.clone());
            }
            url
        });
        out.push(url);
    }
    // Keep the cache to the live window.
    if let Some(c) = cache {
        c.retain(|k, _| present.contains(k));
    }
    if seg_count > 0 {
        cont.last_served_max = cont.last_served_max.max(first + seg_count - 1);
    }
    out.join("\n")
}

/// True once the manifest lists at least `min` segments: a one-segment
/// playlist makes a live player error on its first load.
pub fn manifest_ready(path: &std::path::Path, min: usize) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    text.lines()
        .filter(|l| is_seg_file(l.trim()))
        .nth(min.saturating_sub(1))
        .is_some()
}

/// Seconds of media the manifest lists.
pub fn listed_seconds(path: &std::path::Path) -> f64 {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            l.strip_prefix("#EXTINF:")?
                .split(',')
                .next()?
                .parse::<f64>()
                .ok()
        })
        .sum()
}

/// `<sessionId>/<segFile>` from a remux segment token; None on any other
/// shape, so nothing reaches past the session dir.
pub fn segment_resource(rid: &str) -> Option<(&str, &str)> {
    let slash = rid.rfind('/')?;
    let (session, seg) = (&rid[..slash], &rid[slash + 1..]);
    (slash > 0 && is_seg_file(seg)).then_some((session, seg))
}

#[cfg(test)]
mod tests;
