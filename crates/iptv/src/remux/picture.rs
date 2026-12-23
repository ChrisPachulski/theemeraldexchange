//! Detect repeated pictures using only the viewer's already published segments.

use super::{Plan, Remux, memory};
use media_core::launch::{self, Tool};
use std::ffi::OsString;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

const SAMPLE_TIMEOUT: Duration = Duration::from_secs(6);
const FRAME: usize = 64 * 36;

pub(super) fn sequence(name: &str) -> Option<u64> {
    if !crate::remux_map::is_seg_file(name) {
        return None;
    }
    name[4..9].parse().ok()
}

/// Only the trailing ten seconds of complete, newly published files. No
/// player URLs, open segment or footage from the previous connection.
pub(super) fn window(text: &str, after: Option<u64>) -> Option<(u64, Vec<&str>)> {
    let mut files = Vec::new();
    let mut seconds = 0.0;
    let mut last = None;
    let mut lines = text.lines().rev();
    while seconds < 10.0 {
        let name = lines.next()?.trim();
        if files.len() >= 20 {
            return None;
        }
        let seq = sequence(name)?;
        if after.is_some_and(|old| seq <= old) {
            return None;
        }
        if *last.get_or_insert(seq) != seq + files.len() as u64 {
            return None;
        }
        let dur = lines
            .next()?
            .strip_prefix("#EXTINF:")?
            .split(',')
            .next()?
            .parse::<f64>()
            .ok()?;
        if !dur.is_finite() || !(0.0..=12.0).contains(&dur) || dur == 0.0 {
            return None;
        }
        seconds += dur;
        files.push(name);
    }
    files.reverse();
    Some((last?, files))
}

/// Decode only keyframes. One pipe receives tiny grayscale thumbnails and
/// the other receives timestamps (framecrc) for those frames and the copied
/// audio packets. No audio decode, second provider connection or disk output.
/// Constant-fps output would make repeated frames from a single sample.
pub(super) fn args(files: &[String]) -> Option<Vec<String>> {
    let input = launch::concat_operand(files)?;
    let args = [
        "-v",
        "quiet", // stderr is the framecrc data pipe; -xerror fails a bad sample.
        "-nostdin",
        "-xerror",
        "-protocol_whitelist",
        "file,concat",
        "-skip_frame",
        "nokey",
        "-threads",
        "1",
        "-filter_threads",
        "1",
        "-i",
        &input,
        // A video-only interval may still advertise AAC in the programme
        // map. With no packets it has no sample rate, and mapping that
        // stream would fail the entire check. Select only usable A/V.
        "-map",
        "0:u",
        "-sn",
        "-dn",
        "-vf",
        "scale=64:36:flags=area,format=gray",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-fps_mode:v",
        "passthrough",
        "-c:a",
        "copy",
        "-f",
        "tee",
        "[select=v:f=rawvideo]pipe:1|[f=framecrc]pipe:2",
    ]
    .map(String::from);
    Some(args.to_vec())
}

async fn bounded(pipe: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    const LIMIT: u64 = 512 * 1024;
    let mut bytes = Vec::new();
    if pipe.take(LIMIT).read_to_end(&mut bytes).await? as u64 == LIMIT {
        return Err(std::io::Error::other("oversized picture sample"));
    }
    Ok(bytes)
}

async fn sample(remux: &Remux, plan: &Plan, after: &mut Option<u64>) -> Option<Sample> {
    let _permit = remux.0.picture_slot.try_acquire().ok()?;
    {
        let inner = remux.0.inner.lock().unwrap();
        let session = inner.sessions.get(&plan.session_id)?;
        if !inner.aux.is_empty() || session.last_seen.elapsed() > Duration::from_secs(45) {
            return None;
        }
    }
    let playlist = tokio::fs::read_to_string(&plan.manifest_path).await.ok()?;
    let (end, segments) = window(&playlist, *after)?;
    *after = Some(end);
    let files: Vec<_> = segments
        .iter()
        .map(|file| plan.dir.join(file).to_string_lossy().into_owned())
        .collect();
    if !memory::room_for(1) {
        return None;
    }
    let mut child = launch::command(Tool::Ffmpeg, &remux.0.ffmpeg, &args(&files)?)
        .ok()?
        .current_dir(&plan.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let frames = bounded(child.stdout.take()?);
    let clocks = bounded(child.stderr.take()?);
    tokio::select! {
        out = async { tokio::try_join!(frames, clocks, child.wait()) } => {
            let (frames, clocks, status) = out.ok()?;
            if !status.success() { return None; }
            parse(&frames, &clocks)
        }
        _ = memory::under_pressure() => None,
        _ = tokio::time::sleep(SAMPLE_TIMEOUT) => None,
    }
}

/// ffmpeg's arguments to decode one frame of the local segment `file`.
pub(super) fn decode_args(file: &std::path::Path) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-v", "quiet", "-nostdin"].map(Into::into).into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(OsString::from));
    a.extend(["-threads", "1", "-i"].map(OsString::from));
    a.push(launch::file_operand(file));
    a.extend(
        [
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-f",
            "framecrc",
            "pipe:1",
        ]
        .map(OsString::from),
    );
    a
}

/// Whether a closed segment of a video-copy session still holds a picture an
/// H.264 decoder can produce: one frame, one thread, no provider connection.
/// A provider that changes codec on the open connection leaves ffmpeg copying
/// the new bitstream under the old H.264 label, in segments no player can
/// decode. `None` when the check could not run, which is never a verdict.
pub(super) async fn decodes(remux: &Remux, plan: &Plan, sequence: u64) -> Option<bool> {
    let file = plan.dir.join(format!("seg_{sequence:05}.ts"));
    let run = async {
        let _permit = remux.0.picture_slot.acquire().await.ok()?;
        if !memory::room_for(1) || !tokio::fs::try_exists(&file).await.ok()? {
            return None;
        }
        let mut child = launch::command(Tool::Ffmpeg, &remux.0.ffmpeg, &decode_args(&file))
            .ok()?
            .current_dir(&plan.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let (rows, _) = tokio::try_join!(bounded(child.stdout.take()?), child.wait()).ok()?;
        // framecrc prints "#" headers, then one "stream, dts, ..." row a frame.
        Some(
            rows.split(|&b| b == b'\n')
                .any(|row| row.starts_with(b"0,")),
        )
    };
    tokio::select! {
        verdict = run => verdict,
        _ = memory::under_pressure() => None,
        _ = tokio::time::sleep(SAMPLE_TIMEOUT) => None,
    }
}

/// Polled alongside the current FFmpeg child. Dropping this future cancels
/// an outstanding probe. A new child starts with no picture evidence.
pub(super) async fn watch(remux: &Remux, plan: &Plan, resumed: bool, static_picture: &AtomicBool) {
    let mut detector = Detector::default();
    let mut after = if resumed {
        tokio::fs::read_to_string(&plan.manifest_path)
            .await
            .ok()
            .and_then(|s| s.lines().rev().find_map(sequence))
    } else {
        None
    };
    loop {
        tokio::time::sleep(remux.0.t.picture_interval).await;
        match detector.observe(sample(remux, plan, &mut after).await) {
            Decision::Recover => {
                static_picture.store(true, Ordering::Relaxed);
                return;
            }
            Decision::Static => {
                static_picture.store(true, Ordering::Relaxed);
                tracing::info!("static picture without corroborated clock failure");
            }
            Decision::Continue => {}
        }
    }
}

#[derive(Default)]
struct Detector {
    /// A healthy sample covers one possible transition and two checks.
    /// A long-running slate cannot keep a past broadcast armed forever.
    recent_av: u8,
    prior: Option<(Vec<u8>, Fault)>,
    reported: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    Neither,
    Audio,
    Video,
}

#[derive(Default)]
struct Clock {
    first: Option<i64>,
    last: i64,
    seconds_per_tick: f64,
    count: usize,
}

impl Clock {
    fn span(&self) -> f64 {
        self.last.saturating_sub(self.first.unwrap_or(self.last)) as f64 * self.seconds_per_tick
    }
}

struct Sample {
    motion: bool,
    image: Vec<u8>,
    video: Clock,
    audio: Clock,
}

// A repeated picture may differ by a few luma levels across encodes. A
// different score or small moving graphic still rules out a frozen frame.
fn similar(a: &[u8], b: &[u8]) -> bool {
    let mut delta = 0;
    for (&x, &y) in a.iter().zip(b) {
        let d = x.abs_diff(y);
        if d > 8 {
            return false;
        }
        delta += d as usize;
    }
    delta < FRAME / 2
}

/// Require complete paired outputs. A partial read, error message, dark
/// interval or flat colour must never be treated as a stalled programme.
fn parse(frames: &[u8], data: &[u8]) -> Option<Sample> {
    let mut video = Clock::default();
    let mut audio = Clock::default();
    for line in std::str::from_utf8(data).ok()?.lines() {
        if let Some(kind) = line.strip_prefix("#media_type ")
            && !matches!(kind.trim(), "0: video" | "1: audio")
        {
            return None;
        }
        if let Some(tb) = line.strip_prefix("#tb ") {
            let (stream, ratio) = tb.split_once(':')?;
            let (n, d) = ratio.trim().split_once('/')?;
            let value = n.parse::<f64>().ok()? / d.parse::<f64>().ok()?;
            if !value.is_finite() || value <= 0.0 {
                return None;
            }
            match stream.trim() {
                "0" => video.seconds_per_tick = value,
                "1" => audio.seconds_per_tick = value,
                _ => return None,
            }
            continue;
        }
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let mut row = line.split(',').map(str::trim);
        let index = row.next()?;
        let pts = row.nth(1)?.parse::<i64>().ok()?;
        let clock = match index {
            "0" => &mut video,
            "1" => &mut audio,
            _ => return None,
        };
        if clock.seconds_per_tick == 0.0 {
            return None;
        }
        clock.first.get_or_insert(pts);
        clock.last = pts;
        clock.count += 1;
    }
    // Never infer a freeze from a short capture, sparse keyframes or
    // an unreadable interval. At least one track must cover six seconds.
    if video.count < 3
        || video.span().max(audio.span()) < 6.0
        || frames.len() != FRAME * video.count
    {
        return None;
    }
    let image = &frames[..FRAME];
    let mut motion = false;
    for frame in frames.chunks_exact(FRAME) {
        let mean = frame.iter().map(|&x| x as i32).sum::<i32>() / FRAME as i32;
        if frame.iter().map(|&x| (x as i32 - mean).pow(2)).sum::<i32>() < 16 * FRAME as i32 {
            return None;
        }
        motion |= !similar(image, frame);
    }
    Some(Sample {
        motion,
        image: image.to_vec(),
        video,
        audio,
    })
}

#[derive(Debug, PartialEq)]
enum Decision {
    Continue,
    Static,
    Recover,
}

impl Detector {
    fn observe(&mut self, sample: Option<Sample>) -> Decision {
        let Some(s) = sample else {
            *self = Self::default();
            return Decision::Continue;
        };
        let recently_healthy = self.recent_av > 0;
        self.recent_av = self.recent_av.saturating_sub(1);
        if s.motion {
            if s.video.span() >= 6.0 && s.audio.span() >= 6.0 {
                self.recent_av = 3;
            }
            self.prior = None;
            self.reported = false;
            return Decision::Continue;
        }
        // The muxer can release its last two queued AAC packets well after
        // audio stops. They span only ~21 ms of a ten-second window.
        let fault = if s.audio.span() <= 0.0 || (s.audio.count <= 2 && s.audio.span() < 0.05) {
            Fault::Audio
        } else if s.video.span() <= 0.0 {
            Fault::Video
        } else {
            Fault::Neither
        };
        let repeated = self
            .prior
            .as_ref()
            .is_some_and(|(image, f)| *f == fault && similar(image, &s.image));
        if !repeated {
            // A slate changing to a different slate is not a moving broadcast.
            if self
                .prior
                .as_ref()
                .is_some_and(|(image, _)| !similar(image, &s.image))
            {
                self.recent_av = 0;
            }
            self.prior = Some((s.image, fault));
            self.reported = false;
            return Decision::Continue;
        }
        if recently_healthy && fault != Fault::Neither {
            return Decision::Recover;
        }
        if !self.reported {
            self.reported = true;
            return Decision::Static;
        }
        Decision::Continue
    }
}

/// Fuzz entry: the playlist window and the framecrc/thumbnail sample parser.
/// The first line is the playlist-or-framecrc text; when the input's first
/// byte is odd, thumbnails of the size the parsed frame count calls for are
/// made from the bytes after it, so the picture checks run too.
pub(super) fn fuzz(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    for after in [None, Some(0), Some(u64::from(data.len() as u32))] {
        if let Some((last, files)) = window(&text, after) {
            assert!(!files.is_empty() && files.len() <= 20);
            assert!(files.iter().all(|f| sequence(f).is_some()));
            assert_eq!(sequence(files[files.len() - 1]), Some(last));
        }
    }
    let _ = sequence(&text);
    let (frames, crc) = match data.iter().position(|&b| b == 0) {
        Some(i) => (&data[..i], &data[i + 1..]),
        None => (&data[..0], data),
    };
    let _ = parse(frames, crc);
    let rows = crc
        .split(|&b| b == b'\n')
        .filter(|l| l.first() == Some(&b'0'))
        .count();
    if !frames.is_empty() && rows <= 64 {
        let sized: Vec<u8> = frames.iter().copied().cycle().take(FRAME * rows).collect();
        if let Some(s) = parse(&sized, crc) {
            assert_eq!(s.image.len(), FRAME);
            let mut detector = Detector::default();
            let _ = detector.observe(Some(s));
            let _ = detector.observe(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "requires-ffmpeg")]
    #[test]
    fn real_ffmpeg_uses_closed_local_segments_with_independent_audio_and_video_clocks() {
        use std::process::Command;
        let inspect = |source: &str, audio: bool, lost: bool| {
            let dir = tempfile::tempdir().unwrap();
            let mut encoder = Command::new("ffmpeg");
            encoder.current_dir(dir.path()).args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                &format!("{source}=size=160x90:rate=30"),
            ]);
            if audio {
                encoder.args([
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=48000:cl=stereo",
                    "-c:a",
                    "aac",
                ]);
            }
            let status = encoder
                .args([
                    "-t",
                    "12",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                    "-preset",
                    "ultrafast",
                    "-g",
                    "60",
                    "-sc_threshold",
                    "0",
                    "-bf",
                    "2",
                    "-threads",
                    "1",
                    "-f",
                    "hls",
                    "-hls_time",
                    "2",
                    "-hls_list_size",
                    "40",
                    "-hls_flags",
                    "omit_endlist",
                    "-hls_segment_filename",
                    "seg_%05d.ts",
                    "index.m3u8",
                ])
                .status()
                .unwrap();
            assert!(status.success());
            let playlist = std::fs::read_to_string(dir.path().join("index.m3u8")).unwrap();
            let (_, files) = window(&playlist, None).unwrap();
            let files: Vec<_> = files
                .iter()
                .map(|s| dir.path().join(s).display().to_string())
                .collect();
            if lost {
                // This muxer's first video/audio PIDs are 0x100/0x101.
                // Keep the programme map advertising AAC but drop its packets.
                for file in &files {
                    let original = std::fs::read(file).unwrap();
                    let missing: Vec<_> = original
                        .chunks_exact(188)
                        .filter(|p| u16::from_be_bytes([p[1] & 31, p[2]]) != 0x101)
                        .flatten()
                        .copied()
                        .collect();
                    assert!(missing.len() < original.len());
                    std::fs::write(file, missing).unwrap();
                }
            }
            let out = Command::new("ffmpeg")
                .args(args(&files).unwrap())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            parse(&out.stdout, &out.stderr)
        };
        let live = inspect("testsrc2", true, false).unwrap();
        assert!(live.motion && live.video.span() >= 6.0 && live.audio.span() >= 6.0);
        let scoreboard = inspect("smptebars", true, false).unwrap();
        assert!(!scoreboard.motion && scoreboard.audio.span() >= 6.0);
        let frozen = inspect("smptebars", false, false).unwrap();
        assert!(!frozen.motion && frozen.audio.count == 0 && frozen.video.span() >= 6.0);
        let lost = inspect("smptebars", true, true).unwrap();
        assert!(!lost.motion && lost.audio.count == 0 && lost.video.span() >= 6.0);
        let mut d = Detector::default();
        assert_eq!(d.observe(Some(live)), Decision::Continue);
        assert_eq!(d.observe(Some(lost)), Decision::Continue);
        assert_eq!(d.observe(Some(frozen)), Decision::Recover);
        assert!(
            inspect("color", false, false).is_none(),
            "black frames cannot prove a freeze"
        );
    }

    #[test]
    fn local_windows_never_repeat_old_segments_or_cross_a_clock_reset() {
        let playlist = |first: u64, last: u64| {
            (first..=last)
                .map(|i| format!("#EXTINF:2.0,\nseg_{i:05}.ts\n"))
                .collect::<String>()
        };
        let original = playlist(1, 12);
        let (last, files) = window(&original, None).unwrap();
        assert_eq!(last, 12);
        assert_eq!(files.len(), 5);
        assert!(window(&original, Some(last)).is_none());
        assert!(window(&playlist(6, 16), Some(last)).is_none());
        assert_eq!(
            window(&playlist(6, 17), Some(last)).unwrap().1[0],
            "seg_00013.ts"
        );
        let reset = format!("{original}#EXT-X-DISCONTINUITY\n{}", playlist(13, 15));
        assert!(window(&reset, None).is_none());
        assert!(window(&original.replace("seg_00010.ts", "../outside.ts"), None).is_none());
    }

    // 10 seconds of decoded keyframes and a separate audio clock.
    fn sample(motion: bool, audio: bool, level: u8) -> Option<Sample> {
        let mut frames = Vec::new();
        let mut rows = String::from("#tb 0: 1/30\n#tb 1: 1/48000\n");
        for index in 0..5 {
            let pts = u32::from(index) * 60;
            let value = level * 10 + if motion { index * 10 } else { 0 };
            frames.extend((0..FRAME).map(|i| if i % 2 == 0 { value } else { 200 }));
            rows.push_str(&format!("0, {pts}, {pts}, 1, 2304, 0x{value:08x}\n"));
            if audio {
                let t = u32::from(index) * 96000;
                rows.push_str(&format!("1, {t}, {t}, 1024, 12, 0x11111111\n"));
            }
        }
        parse(&frames, rows.as_bytes())
    }

    #[test]
    fn repeated_static_video_with_stalled_audio_requires_prior_healthy_playback() {
        let mut d = Detector::default();
        let still = || sample(false, false, 5);
        assert_eq!(d.observe(still()), Decision::Continue);
        assert_eq!(d.observe(still()), Decision::Static);
        assert_eq!(d.observe(sample(true, true, 8)), Decision::Continue);
        assert_eq!(d.observe(still()), Decision::Continue);
        assert_eq!(d.observe(still()), Decision::Recover);
    }

    #[test]
    fn one_transition_and_a_final_pair_of_audio_packets_do_not_mask_the_freeze() {
        let mut d = Detector::default();
        d.observe(sample(true, true, 5));
        let mut crossing = sample(true, true, 5).unwrap();
        crossing.audio.last = 48000 * 2;
        d.observe(Some(crossing));
        d.observe(sample(false, false, 5));
        let mut residual = sample(false, true, 5).unwrap();
        residual.audio.count = 2;
        residual.audio.last = 1024;
        assert_eq!(d.observe(Some(residual)), Decision::Recover);
    }

    #[test]
    fn an_old_baseline_cannot_arm_a_permanent_slate() {
        let mut d = Detector::default();
        d.observe(sample(true, true, 5));
        for _ in 0..4 {
            d.observe(sample(false, true, 5));
        }
        d.observe(sample(false, false, 5));
        assert_ne!(d.observe(sample(false, false, 5)), Decision::Recover);
    }

    #[test]
    fn silence_with_an_advancing_audio_clock_and_a_scoreboard_is_not_a_freeze() {
        let mut d = Detector::default();
        d.observe(sample(true, true, 1));
        let graphic = || sample(false, true, 9);
        assert_eq!(d.observe(graphic()), Decision::Continue);
        assert_eq!(d.observe(graphic()), Decision::Static);
        assert_ne!(d.observe(graphic()), Decision::Recover);
    }

    #[test]
    fn changing_slates_incomplete_footage_and_video_only_are_not_actionable() {
        let mut d = Detector::default();
        let still = || sample(false, false, 9);
        d.observe(sample(true, true, 1));
        d.observe(still());
        assert_ne!(d.observe(sample(false, false, 8)), Decision::Recover);
        assert_eq!(d.observe(None), Decision::Continue);
        assert_ne!(d.observe(sample(false, false, 8)), Decision::Recover);
        d.observe(sample(true, false, 1));
        d.observe(still());
        assert_ne!(d.observe(still()), Decision::Recover);
    }
}
