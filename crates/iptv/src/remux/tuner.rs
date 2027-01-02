//! The live encoder of a tuner channel: ffmpeg fed from the channel's hub
//! (`tuner::hub`) through its stdin, writing the same HLS session directory as
//! a provider remux, under the same session registry.
//!
//! It differs from the provider path (which it leaves alone) in that nothing is
//! guessed. The hub knows the codecs, the scan type and the sound layout, so
//! ffmpeg barely probes, and the input starts at a random access point some
//! seconds back, so the first segment is made from what is already in memory:
//!
//! - Picture: MPEG-2 and interlaced H.264 are encoded at one frame per field
//!   (59.94) through bwdif, which only touches frames that are interlaced.
//!   Progressive 720p59.94 stays that. Progressive H.264 with IDR pictures is
//!   copied. How much picture is attempted is a [`Rung`]: the CPU budget picks
//!   one, and an encoder that falls behind is replaced by the next cheaper.
//! - Sound: AAC with the source's 2 or 6 channels; AC-3 as it is for a client
//!   that plays it ([`Audio::Ac3`]).
//! - Captions: CEA-608/708 travels from the MPEG-2 user data into the H.264 SEI
//!   (libx264 `a53cc`), and with a copied picture on its own.
//! - Segments: a tenth of a second at first, one second in the end
//!   ([`KEYFRAMES`]).
//! - Process start: for the formats on the warm channels and those watched last
//!   an ffmpeg is started already and waits for input ([`Spare`]), which costs
//!   its memory and no CPU.
//!
//! A change of picture format, or a sound layout with more channels than are
//! being made, ends the input; ffmpeg finishes its last segment, and the next
//! one appends to the same playlist after a discontinuity. An encoder replaced
//! by a cheaper one ends at a random access point too, so nothing is missing in
//! between. Its last pictures get their sound, which the broadcast sends later
//! ([`finish_sound`]).

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use media_core::launch::{self, Tool};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::{Instant, sleep, sleep_until};

use super::{Remux, SEG_OPEN_RE, Session, Sig, Started, history, safe_id_part, video_clock_filter};
use crate::tuner::hub::{Event, Hub, Join, Reader};
use crate::tuner::ts::{
    AudioCodec, AudioInfo, AudioTrim, Key, SoundTail, StreamInfo, VideoCodec, VideoInfo, pair_sound,
};

/// How far back a warm channel is joined: the player's cushion.
const BACKLOG: Duration = Duration::from_secs(3);
/// An encoder that has fallen this far behind the broadcast skips to it: what
/// it would make is too old to show.
const TOO_OLD: Duration = Duration::from_secs(5);
/// The sound's layout is waited for this long after the first picture.
const AUDIO_WAIT: Duration = Duration::from_millis(400);
/// Data goes in and no segment comes out for this long: replace ffmpeg.
const STALL: Duration = Duration::from_secs(8);
/// An encoder is judged this long after its start, when it has to be working
/// through the backlog clearly faster than it plays, or, with none to speak
/// of, not be falling behind...
const FIRST_LOOK: Duration = Duration::from_millis(2500);
const FIRST_GAIN: Duration = Duration::from_millis(800);
const FIRST_SLACK: Duration = Duration::from_millis(1200);
/// ...and from then on, when it has to be nearly live.
const JUDGE_AFTER: Duration = Duration::from_secs(8);
const TOO_FAR_BEHIND: Duration = Duration::from_secs(3);
/// One that can still keep pace gets this long to reach a random access point.
const CUT_WAIT: Duration = Duration::from_millis(1500);
/// The sound of the last pictures before a seam comes within this.
const SOUND_WAIT: Duration = Duration::from_millis(900);
/// A rung that was too much is not tried again for this long.
const SLOW_MEMORY: Duration = Duration::from_secs(10 * 60);
/// Launches in a row that died young before the session is given up.
const MAX_YOUNG_DEATHS: u32 = 3;

/// What the client can play.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audio {
    Aac,
    /// AC-3 is passed through; anything else still becomes AAC.
    Ac3,
}

/// What a viewer of a tuner channel is getting.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Picture {
    #[serde(skip)]
    pub device_id: String,
    pub channel: i64,
    pub source_height: u32,
    pub height: u32,
    /// Smaller than the broadcast, or made with the cheapest settings, because
    /// there is not enough CPU for more.
    pub reduced_for_cpu: bool,
    /// The settings that change it (only when `reduced_for_cpu`).
    pub change_with: Vec<&'static str>,
}

impl Picture {
    fn of(hub: &Hub, r: &Recipe, pinned: bool) -> Picture {
        let source = r.info.video.map_or(0, |v| v.height);
        let height = match r.copies_video() {
            true => source,
            false => source.min(r.rung.height()).min(r.max_height as u32),
        };
        // Without a CPU limit it would be Full at `max_height`.
        let reduced = !r.copies_video()
            && !pinned
            && (height < source.min(r.max_height as u32) || r.rung == Rung::Least);
        Picture {
            device_id: hub.channel.device_id.clone(),
            channel: hub.channel.stream_id,
            source_height: source,
            height,
            reduced_for_cpu: reduced,
            change_with: match reduced {
                true => vec!["IPTV_CPUS", "IPTV_TUNER_MAX_HEIGHT"],
                false => Vec::new(),
            },
        }
    }
}

/// How much picture is attempted, dearest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rung {
    /// Up to 1080 lines at 59.94.
    Full,
    /// Up to 720 lines at 59.94.
    Reduced,
    /// The same with the cheapest encoder settings.
    Least,
}

impl Rung {
    fn cheaper(self) -> Option<Rung> {
        match self {
            Rung::Full => Some(Rung::Reduced),
            Rung::Reduced => Some(Rung::Least),
            Rung::Least => None,
        }
    }

    fn height(self) -> u32 {
        match self {
            Rung::Full => 1080,
            _ => 720,
        }
    }

    fn preset(self) -> &'static str {
        match self {
            Rung::Least => "ultrafast",
            _ => "superfast",
        }
    }

    /// Free cores to ask for before trying it: twice what it uses while it
    /// keeps pace, because at the start it has to run well ahead of the player.
    /// Measured use per second of 1080i (2.3 GHz Xeon, software tuner's test
    /// picture, decode and bwdif included): 1.6 Full, 0.95 Reduced, 0.7 Least.
    /// When 1.3 times the use was enough, warm starts of 1080i froze.
    fn cores(self, source_height: u32) -> f64 {
        if source_height <= 576 {
            return 0.8;
        }
        match self {
            Rung::Full if source_height > 720 => 3.0,
            Rung::Full | Rung::Reduced => 1.8,
            Rung::Least => 0.0,
        }
    }

    /// The dearest rung that fits `cores`, no dearer than `at_most`.
    pub fn pick(cores: f64, source_height: u32, at_most: Rung) -> Rung {
        [Rung::Full, Rung::Reduced, Rung::Least]
            .into_iter()
            .find(|r| *r >= at_most && r.cores(source_height) <= cores)
            .unwrap_or(Rung::Least)
    }
}

/// What the machine's CPU has been doing for the last seconds. The load
/// average is no use here: it looks back a minute, and counts a waiting thread
/// like a busy one.
#[derive(Default)]
pub(super) struct CpuMeter {
    /// CPU time of the tuner encoders, in clock ticks.
    own: AtomicU64,
    /// (when, idle ticks of all cores, own ticks).
    samples: Mutex<VecDeque<(Instant, u64, u64)>>,
}

/// Linux counts CPU time in hundredths of a second for user space.
const TICKS: f64 = 100.0;
const METER_WINDOW: Duration = Duration::from_secs(4);
const METER_MIN: Duration = Duration::from_millis(900);

impl CpuMeter {
    /// Add what `pid` used since it had used `before`; returns its total.
    fn child(&self, pid: u32, before: u64) -> u64 {
        let used = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| process_ticks(&s))
            .unwrap_or(before);
        self.own
            .fetch_add(used.saturating_sub(before), Ordering::Relaxed);
        used
    }

    fn sample(&self) {
        let Some(idle) = std::fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|s| idle_ticks(&s))
        else {
            return;
        };
        let now = Instant::now();
        let mut v = self.samples.lock().unwrap();
        // The oldest one kept is the first that is a window old.
        while v
            .get(1)
            .is_some_and(|s| now.duration_since(s.0) >= METER_WINDOW)
        {
            v.pop_front();
        }
        // Before a pause: says nothing about now.
        while v
            .front()
            .is_some_and(|s| now.duration_since(s.0) > 3 * METER_WINDOW)
        {
            v.pop_front();
        }
        v.push_back((now, idle, self.own.load(Ordering::Relaxed)));
    }

    /// Cores idle and cores used by the tuner encoders, lately.
    fn read(&self) -> Option<(f64, f64)> {
        self.sample();
        let v = self.samples.lock().unwrap();
        let (a, b) = (v.front()?, v.back()?);
        let secs = b.0.duration_since(a.0);
        (secs >= METER_MIN).then(|| {
            let per = |x: u64, y: u64| y.saturating_sub(x) as f64 / TICKS / secs.as_secs_f64();
            (per(a.1, b.1), per(a.2, b.2))
        })
    }
}

/// utime + stime of a `/proc/<pid>/stat` line. The name in it can hold spaces.
fn process_ticks(stat: &str) -> Option<u64> {
    let mut f = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    Some(f.next()?.parse::<u64>().ok()? + f.next()?.parse::<u64>().ok()?)
}

/// idle + iowait of the first line of `/proc/stat`.
fn idle_ticks(stat: &str) -> Option<u64> {
    let mut f = stat
        .lines()
        .next()?
        .strip_prefix("cpu ")?
        .split_whitespace();
    Some(f.nth(3)?.parse::<u64>().ok()? + f.next()?.parse::<u64>().ok()?)
}

/// Cores one encoder can count on now, of `encoders` that will be running, it
/// included: this container's quota, or what the machine has left if less.
fn cpu_budget(meter: &CpuMeter, encoders: usize) -> f64 {
    let all = std::thread::available_parallelism().map_or(2.0, |n| n.get() as f64);
    let quota = std::fs::read_to_string("/sys/fs/cgroup/cpu.max")
        .ok()
        .and_then(|s| {
            let (q, p) = s.trim().split_once(' ')?;
            Some(q.parse::<f64>().ok()? / p.parse::<f64>().ok()?)
        })
        .unwrap_or(all);
    match meter.read() {
        Some((idle, own)) => measured_budget(quota, idle, own, encoders),
        None => budget(all, quota, load(), encoders),
    }
}

/// The machine's one-minute load average, from `getloadavg(3)`: glibc reads
/// the first number of /proc/loadavg, and macOS has one too. `None` when the
/// platform cannot say.
fn load() -> Option<f64> {
    let mut avg = [0f64; 1];
    // SAFETY: getloadavg writes at most the one double asked for.
    let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
    (n >= 1).then_some(avg[0])
}

/// The encoder being started takes the place of one that ran in the measured
/// time; the others go on using what they use.
fn measured_budget(quota: f64, idle: f64, own: f64, encoders: usize) -> f64 {
    let replaced = own / encoders.max(1) as f64;
    (idle + replaced).min(quota - (own - replaced)).max(0.5)
}

/// Before anything was measured. `load`: the last minute's run queue, which has
/// this service's own encoders in it, at up to two each.
fn budget(all: f64, quota: f64, load: Option<f64>, encoders: usize) -> f64 {
    let others = (load.unwrap_or(0.0) - 2.0 * encoders as f64).max(0.0);
    (all - others).max(all / 4.0).min(quota).max(0.5) / encoders.max(1) as f64
}

/// What one launch encodes.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Recipe {
    pub info: StreamInfo,
    pub audio: Audio,
    pub rung: Rung,
    pub threads: u64,
    pub max_height: u64,
    /// See [`doubles_captions`].
    pub doubles_captions: bool,
}

/// Every shape of the encoder's arguments, for the launch-argument tests.
pub(super) fn fuzz_args() -> impl Iterator<Item = Vec<String>> {
    let recipe = |interlaced: bool, audio: Audio, channels: u8| Recipe {
        info: StreamInfo {
            video: Some(VideoInfo {
                codec: VideoCodec::H264,
                width: 1280,
                height: 720,
                fps: (30, 1),
                interlaced,
                idr: true,
            }),
            audio: Some(AudioInfo {
                codec: AudioCodec::Ac3,
                channels,
            }),
        },
        audio,
        rung: Rung::Full,
        threads: 2,
        max_height: 1080,
        doubles_captions: interlaced,
    };
    [
        (false, Audio::Ac3, 6),
        (true, Audio::Aac, 6),
        (true, Audio::Aac, 2),
    ]
    .into_iter()
    .flat_map(move |(i, a, c)| [false, true].map(|r| recipe(i, a, c).args("index.m3u8", r)))
}

impl Recipe {
    fn copies_video(&self) -> bool {
        self.info.video.is_some_and(|v| {
            v.codec == VideoCodec::H264
                && !v.interlaced
                && v.idr
                && (v.height as u64) <= self.max_height
        })
    }

    fn passes_ac3(&self) -> bool {
        self.audio == Audio::Ac3 && self.info.audio.is_some_and(|a| a.codec == AudioCodec::Ac3)
    }

    fn channels(&self) -> u8 {
        match self.info.audio {
            Some(a) if a.channels > 2 => 6,
            _ => 2,
        }
    }

    /// Can this launch go on when the stream becomes `new`?
    fn covers(&self, new: &StreamInfo) -> bool {
        let sound = self.passes_ac3() || new.audio.is_none_or(|a| a.channels <= self.channels());
        // `idr` is per picture: a recovery point is not a new format, except
        // for a copy, which must be cut at IDRs.
        let v = |i: &StreamInfo| i.video.map(|v| VideoInfo { idr: false, ..v });
        sound && v(&self.info) == v(new)
    }

    /// Frames per second out, about: one per field of interlaced video.
    fn fps(&self) -> f64 {
        let v = self.info.video;
        let (n, d) = v.map(|v| v.fps).filter(|(n, _)| *n > 0).unwrap_or((30, 1));
        // A broadcast can claim any rate at all.
        let fps = (n as f64 / d.max(1) as f64).clamp(1.0, 120.0);
        if v.is_none_or(|v| v.interlaced) {
            // Film coded at 23.976 with repeat flags is 29.97 on air.
            if fps < 24.5 { 60.0 } else { fps * 2.0 }
        } else {
            fps
        }
    }

    pub fn args(&self, manifest: &str, resume: bool) -> Vec<String> {
        let s = |v: &str| v.to_string();
        let mut a: Vec<String> = [
            "-hide_banner",
            "-loglevel",
            "info",
            "-nostats",
            // The input is a pipe from this process: ffmpeg opens no socket.
            "-protocol_whitelist",
            "file,pipe",
            "-fflags",
            "+discardcorrupt+genpts",
            // A clock jump over a second is taken out, not waited out.
            "-dts_delta_threshold",
            "1",
            // One picture and one frame of sound are enough to confirm what
            // the hub already said.
            "-probesize",
            "1000000",
            "-analyzeduration",
            // Paid in full on a channel tuned just now, whose stream comes in
            // real time.
            if self.passes_ac3() {
                PROBE_COPY
            } else {
                PROBE_US
            },
            "-fpsprobesize",
            "0",
            "-f",
            "mpegts",
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
        ]
        .map(s)
        .to_vec();
        if self.copies_video() {
            a.extend(["-c:v", "copy", "-copytb", "1", "-bsf:v"].map(s));
            a.push(video_clock_filter());
        } else {
            let height = (self.rung.height() as u64).min(self.max_height);
            let mut vf = String::new();
            if self.info.video.is_none_or(|v| v.interlaced) {
                // Interlaced frames only, one frame per field.
                vf.push_str("bwdif=mode=send_field:deint=interlaced,");
                if self.doubles_captions {
                    vf.push_str(SECOND_FIELD_CAPTIONS);
                }
            }
            vf.push_str(&format!(
                "scale=-2:min({height}\\,ih):flags=bilinear,format=yuv420p"
            ));
            a.extend([s("-vf"), vf]);
            // Each frame at its own time. A constant rate would repeat the
            // progressive frames inside an interlaced channel, captions and all.
            a.extend(["-fps_mode", "vfr"].map(s));
            a.extend(["-c:v", "libx264", "-preset", self.rung.preset()].map(s));
            a.extend(
                [
                    // No lookahead or frame-thread delay: the first segment
                    // closes with its own last frame.
                    "-tune",
                    "zerolatency",
                    "-a53cc",
                    "1",
                    "-crf",
                    "22",
                    "-maxrate",
                ]
                .map(s),
            );
            let source = self.info.video.map_or(1080, |v| v.height as u64);
            let kbit = match height.min(source) {
                0..=576 => 3500,
                577..=720 => 8000,
                _ => 12000,
            };
            a.extend([
                format!("{kbit}k"),
                s("-bufsize"),
                format!("{}k", kbit * 3 / 2),
            ]);
            // Every keyframe starts a segment: no others than the schedule's.
            a.extend(["-g".into(), format!("{}", (self.fps() * 4.0).round())]);
            a.extend(["-sc_threshold", "0", "-force_key_frames"].map(s));
            a.push(s(KEYFRAMES));
            a.extend([s("-threads"), self.threads.to_string()]);
        }
        if self.passes_ac3() {
            a.extend(["-c:a", "copy"].map(s));
        } else if self.channels() == 6 {
            a.extend(["-c:a", "aac", "-b:a", "384k", "-af"].map(s));
            // A stereo stretch keeps its two channels inside the 5.1 layout.
            a.push(format!("{RESYNC},aformat=channel_layouts=5.1"));
        } else {
            a.extend(["-c:a", "aac", "-b:a", "160k", "-af"].map(s));
            a.push(format!("{RESYNC},aformat=channel_layouts=stereo"));
        }
        a.extend(
            [
                "-avoid_negative_ts",
                "make_zero",
                "-max_muxing_queue_size",
                "1024",
                "-f",
                "hls",
                "-hls_time",
                "0.05",
                "-hls_list_size",
                "60",
                "-hls_flags",
            ]
            .map(s),
        );
        a.push(s(if resume {
            "delete_segments+append_list+omit_endlist+discont_start"
        } else {
            "delete_segments+omit_endlist"
        }));
        a.extend(["-hls_segment_filename", "seg_%05d.ts"].map(s));
        a.push(manifest.into());
        a
    }
}

/// Drops the captions from the second frame of a deinterlaced pair: the one
/// that follows a first one within less than a frame. Register 0 holds the
/// last frame's time plus one, register 1 whether it was a second. Evaluated
/// more than once per frame, so the same time gives the same answer.
const SECOND_FIELD_CAPTIONS: &str = "sidedata=mode=delete:type=A53_CC:enable='if(eq(t+1,ld(0)),ld(1),st(1,lt(t+1-ld(0),0.025)*not(ld(1)))+0*st(0,t+1))',";

/// Before 6.1 ffmpeg's deinterlacers put a frame's captions on both of the
/// frames they make of it, and every letter would arrive twice. `version` is
/// the first line of `ffmpeg -version`; a development build counts as new.
fn doubles_captions(version: &str) -> bool {
    let v = version.strip_prefix("ffmpeg version ").unwrap_or("");
    let v = v.trim_start_matches('n');
    let mut n = v
        .split(|c: char| !c.is_ascii_digit())
        .map(|p| p.parse::<u32>().ok());
    match (n.next().flatten(), n.next().flatten()) {
        (Some(major), minor) => (major, minor.unwrap_or(0)) < (6, 1),
        _ => false,
    }
}

/// `first_pts`: silence from the first picture to the first sound, if there is
/// any between them. Without sound in the first segment a browser sets itself up
/// for a channel that has none, and fails or stalls when it comes.
const RESYNC: &str = "aresample=async=1:min_hard_comp=0.020:first_pts=0";
/// Keyframe times, each the end of a segment: every 0.1 s to 2 s, 0.2 s to 5 s,
/// 0.3 s to 8 s, 0.5 s to 13 s, and every second from there.
///
/// The first is short because its length is part of every channel change. The
/// next ones must not be longer: on a channel tuned just now the media comes in
/// real time, so a segment is ready only as long after the one before as it
/// lasts, and the player has no more in hand than the first one and the time it
/// took to show it (about 0.07 s). They may grow as its cushion does (the
/// player runs 7% slow until it has one).
const KEYFRAMES: &str = "expr:gte(t,if(lt(n_forced,21),n_forced*0.1,if(lt(n_forced,36),2+(n_forced-20)*0.2,if(lt(n_forced,46),5+(n_forced-35)*0.3,if(lt(n_forced,56),8+(n_forced-45)*0.5,n_forced-42)))))";

/// An ffmpeg started ahead and blocked on its empty stdin, for whatever channel
/// needs exactly these arguments next. Its files go to its working directory,
/// which becomes the session's by a rename. Dropping it ends it.
pub(super) struct Spare {
    child: Child,
    args: Vec<String>,
    dir: std::path::PathBuf,
}

/// What every launch calls its playlist, in its own directory.
const MANIFEST: &str = "index.m3u8";
/// How much stream ffmpeg reads before it starts, in microseconds. Decoding
/// finds out for itself what the sound is; copying AC-3 has to know first.
const PROBE_US: &str = "40000";
const PROBE_COPY: &str = "200000";
/// Waiting encoders at most, and how many recently watched formats have one.
const MAX_SPARES: usize = 4;
const RECENT_FORMATS: usize = 2;

/// Spares are started this long after the last change of what is held warm: a
/// channel change needs the CPU for itself.
const SPARE_DELAY: Duration = Duration::from_millis(800);
/// A channel tuned just now is waited for this long.
const SPARE_WAIT: Duration = Duration::from_secs(4);

/// One tuner session's launches.
struct Plan {
    session_id: String,
    stream_id: String,
    dir: std::path::PathBuf,
    manifest_path: std::path::PathBuf,
    audio: Audio,
}

/// Why feeding ended.
enum FeedEnd {
    /// The hub closed: nobody holds the channel.
    Closed,
    /// ffmpeg stopped reading.
    Broken,
    /// The stream is something this launch does not cover, from here on.
    Format(Key),
    /// Told to stop so a cheaper launch can take over, which continues here;
    /// None when this one was too slow to get to a good place.
    Cheaper(Option<Key>),
}

/// How far behind the broadcast the input of an encoder is.
#[derive(Default)]
struct Lag {
    ms: AtomicU64,
    /// At its start.
    first_ms: AtomicU64,
    /// [`STAY`], or how this encoder is to make way for a cheaper one.
    way: AtomicU8,
}

const STAY: u8 = 0;
/// At the next random access point.
const NEXT_START: u8 = 1;
/// At once: it does not even keep pace.
const NOW: u8 = 2;

/// Give the pictures before `to` the sound that is sent after them.
async fn finish_sound(stdin: &mut ChildStdin, hub: &Arc<Hub>, to: &Key) {
    let (Some(until), (Some(pid), _)) = (to.pts, hub.pids()) else {
        return;
    };
    let tail = SoundTail::new(until, pid);
    let mut rest = hub.reader(Join::From(to.offset), false);
    let all = async {
        loop {
            match rest.next().await {
                Some(Event::Data(d)) => {
                    let (sound, done) = tail.take(&d.bytes);
                    if stdin.write_all(&sound).await.is_err() || done {
                        return;
                    }
                }
                Some(Event::Format(_)) => {}
                Some(Event::Gap(_)) | None => return,
            }
        }
    };
    let _ = tokio::time::timeout(SOUND_WAIT, all).await;
}

/// Copy the hub into ffmpeg until something ends it. Dropping `stdin` at the
/// end lets ffmpeg finish the segment it is on.
async fn feed(
    mut stdin: ChildStdin,
    reader: &mut Reader,
    recipe: &Recipe,
    lag: &Lag,
    session_id: &str,
    sound_from: Option<u64>,
) -> FeedEnd {
    let mut trim = Some(AudioTrim::new(sound_from, reader.hub().pids().0));
    // What is in the ring already goes in with the sound beside its pictures,
    // so the first segments do not wait for pictures that come later.
    let mut backlog: Option<Vec<u8>> = Some(Vec::new());
    let mut held = None;
    let mut behind = 0;
    let began = Instant::now();
    // Told to make way: since when and from where, and where that will be.
    let mut asked: Option<(Instant, u64)> = None;
    let mut end: Option<Key> = None;
    loop {
        let way = lag.way.load(Ordering::Relaxed);
        if way != STAY && backlog.is_none() {
            let at = reader.position().unwrap_or(0);
            let (since, from) = *asked.get_or_insert((Instant::now(), at));
            if way == NOW || (end.is_none() && since.elapsed() > CUT_WAIT) {
                return FeedEnd::Cheaper(None);
            }
            if end.is_none() {
                end = reader.hub().key_from(from);
                if let Some(k) = &end {
                    reader.stop_at(k.offset);
                }
            }
        }
        if let Some(k) = end
            && reader.position().is_some_and(|p| p >= k.offset)
        {
            finish_sound(&mut stdin, reader.hub(), &k).await;
            return FeedEnd::Cheaper(Some(k));
        }
        let ev = match held.take() {
            Some(ev) => Some(ev),
            None => match reader.ready() {
                Some(ev) => Some(ev),
                None => {
                    if let Some(b) = backlog.take() {
                        let b = match reader.hub().pids() {
                            (Some(a), Some(v)) => pair_sound(&b, a, v),
                            _ => b,
                        };
                        let slices = b.chunks(64 * 1024);
                        let n = slices.len() as u64;
                        for (i, part) in slices.enumerate() {
                            if stdin.write_all(part).await.is_err() {
                                return FeedEnd::Broken;
                            }
                            if lag.way.load(Ordering::Relaxed) == NOW {
                                return FeedEnd::Cheaper(None);
                            }
                            // Time passed since, minus what was worked off.
                            let now = began.elapsed().as_millis() as u64 + behind;
                            let left = behind * (n - 1 - i as u64) / n;
                            lag.ms
                                .store(now.saturating_sub(behind - left), Ordering::Relaxed);
                        }
                        // It may have been told to make way meanwhile.
                        continue;
                    }
                    reader.next().await
                }
            },
        };
        // Anything but plain data ends the backlog, and comes after it.
        let plain = matches!(&ev, Some(Event::Data(_)))
            || matches!(&ev, Some(Event::Format(k)) if recipe.covers(&k.info));
        if !plain && backlog.is_some() {
            held = ev;
            let b = backlog.take().unwrap_or_default();
            if stdin.write_all(&b).await.is_err() {
                return FeedEnd::Broken;
            }
            continue;
        }
        match ev {
            None => return FeedEnd::Closed,
            Some(Event::Format(key)) => {
                if !recipe.covers(&key.info) {
                    finish_sound(&mut stdin, reader.hub(), &key).await;
                    return FeedEnd::Format(key);
                }
                trim.get_or_insert_with(|| AudioTrim::new(key.pts, reader.hub().pids().0));
            }
            Some(Event::Gap(g)) => tracing::warn!(
                session_id,
                reason = ?g.reason,
                ms = g.to.duration_since(g.from).unwrap_or_default().as_millis() as u64,
                lost_bytes = g.lost_bytes,
                "gap in the tuner stream"
            ),
            Some(Event::Data(d)) => {
                let bytes = match &mut trim {
                    Some(t) => t.apply(&d.bytes),
                    None => (&d.bytes[..]).into(),
                };
                lag.ms
                    .store(d.at.elapsed().as_millis() as u64, Ordering::Relaxed);
                if let Some(b) = &mut backlog {
                    // The oldest byte not written yet is this far behind.
                    if b.is_empty() {
                        behind = lag.ms.load(Ordering::Relaxed);
                        lag.first_ms.store(behind, Ordering::Relaxed);
                    }
                    lag.ms.store(behind, Ordering::Relaxed);
                    b.extend_from_slice(&bytes);
                    continue;
                }
                if d.at.elapsed() > TOO_OLD && end.is_none() && reader.newer_start() {
                    tracing::warn!(session_id, "the encoder is too far behind; skipping to now");
                    reader.rejoin(Join::Within(Duration::from_secs(1)));
                    trim = None;
                    continue;
                }
                // A write blocks for as long as ffmpeg is busy; the
                // hub does not wait for it.
                if stdin.write_all(&bytes).await.is_err() {
                    return FeedEnd::Broken;
                }
            }
        }
    }
}

impl Remux {
    /// Start the encoder session of a tuner channel for `sub`, reading `hub`.
    pub fn start_tuner(
        &self,
        stream_id: &str,
        sub: &str,
        hub: &Arc<Hub>,
        audio: Audio,
    ) -> Result<Started, String> {
        self.note_activity();
        let sh = &self.0;
        let n = sh.ids.fetch_add(1, Ordering::SeqCst);
        let ms = chrono::Utc::now().timestamp_millis();
        let session_id = format!("remux:{stream_id}:{}:{ms}-{n}", safe_id_part(sub));
        *sh.last_tune.lock().unwrap() = Instant::now();
        let dir = sh
            .tmp_dir
            .join(super::boot_sweep::session_dir_name(&session_id));
        std::fs::create_dir_all(&dir).map_err(|e| format!("remux dir: {e}"))?;
        let plan = Plan {
            session_id: session_id.clone(),
            stream_id: stream_id.into(),
            manifest_path: dir.join(MANIFEST),
            dir: dir.clone(),
            audio,
        };
        let started = Started {
            session_id: session_id.clone(),
            dir,
            manifest_path: plan.manifest_path.clone(),
        };
        let (tx, rx) = unbounded_channel();
        let now = Instant::now();
        sh.inner.lock().unwrap().sessions.insert(
            session_id,
            Session {
                stream_id: stream_id.into(),
                sub: sub.into(),
                started_at: now,
                last_seen: now,
                // The hub knows the formats; no launch waits on a probe.
                settled: true,
                child: n,
                ctl: tx,
                picture: None,
                others: Vec::new(),
            },
        );
        let reader = hub.reader(Join::Within(BACKLOG), false);
        tokio::spawn(supervise(self.clone(), plan, reader, n, rx));
        Ok(started)
    }

    /// Have an encoder waiting for each format on `hubs` (the warm channels)
    /// and for the formats watched last, which a cold channel is likely to
    /// have too. None while nobody watches and nothing is warm.
    pub fn prepare(&self, hubs: Vec<Arc<Hub>>) {
        let turn = self.0.spare_turn.fetch_add(1, Ordering::SeqCst) + 1;
        let me = self.clone();
        tokio::spawn(async move {
            let sh = &me.0;
            sleep(SPARE_DELAY).await;
            me.ask_version().await;
            let until = Instant::now() + SPARE_WAIT;
            let mut formats: Vec<StreamInfo> = Vec::new();
            for hub in &hubs {
                while hub.info().is_none() && !hub.is_closed() && Instant::now() < until {
                    hub.stirred(Duration::from_millis(200)).await;
                }
                formats.extend(hub.info().filter(|_| !hub.is_closed()));
            }
            if !hubs.is_empty() || me.encoders() > 0 {
                formats.extend(sh.recent.lock().unwrap().iter().copied());
            }
            let audio = *sh.last_audio.lock().unwrap();
            // By the time it is used it is one of the running encoders, in the
            // place of the one its viewer leaves.
            let encoders = me.encoders().max(1);
            let mut wanted: Vec<Vec<String>> = Vec::new();
            for f in formats {
                let args = me.recipe(f, audio, encoders).args(MANIFEST, false);
                if !wanted.contains(&args) && wanted.len() < MAX_SPARES {
                    wanted.push(args);
                }
            }
            // Superseded, or somebody is tuning right now.
            let current = || {
                sh.spare_turn.load(Ordering::SeqCst) == turn
                    && sh.last_tune.lock().unwrap().elapsed() >= SPARE_DELAY
            };
            if !current() {
                return;
            }
            let gone: Vec<Spare> = {
                let mut spares = sh.spares.lock().unwrap();
                let (keep, gone): (Vec<Spare>, Vec<Spare>) =
                    spares.drain(..).partition(|s| wanted.contains(&s.args));
                wanted.retain(|w| !keep.iter().any(|s| s.args == *w));
                *spares = keep;
                gone
            };
            for s in gone {
                super::remove_dir(&s.dir);
            }
            for args in wanted {
                if !current() || !super::memory::room_for(1) {
                    return;
                }
                let n = sh.ids.fetch_add(1, Ordering::SeqCst);
                let dir = sh.tmp_dir.join(super::boot_sweep::spare_dir_name(n));
                if std::fs::create_dir_all(&dir).is_err() {
                    return;
                }
                match me.launch(&args, &dir) {
                    Ok(child) => sh.spares.lock().unwrap().push(Spare { child, args, dir }),
                    Err(e) => tracing::warn!("ffmpeg error: {e}"),
                }
            }
        });
    }

    /// The waiting encoder that makes `recipe`, or the same with a cheaper
    /// picture (what was affordable when it was started).
    fn take_spare(&self, recipe: &Recipe) -> Option<(Spare, Recipe)> {
        let mut spares = self.0.spares.lock().unwrap();
        // One can have died while it waited.
        spares.retain_mut(|s| {
            let alive = matches!(s.child.try_wait(), Ok(None));
            if !alive {
                super::remove_dir(&s.dir);
            }
            alive
        });
        [Rung::Full, Rung::Reduced, Rung::Least]
            .into_iter()
            .filter(|rung| *rung >= recipe.rung)
            .find_map(|rung| {
                let recipe = Recipe {
                    rung,
                    ..recipe.clone()
                };
                let args = recipe.args(MANIFEST, false);
                let i = spares.iter().position(|s| s.args == args)?;
                Some((spares.swap_remove(i), recipe))
            })
    }

    /// End every waiting encoder (shutdown).
    pub(super) fn drop_spares(&self) {
        self.0.spare_turn.fetch_add(1, Ordering::SeqCst);
        for s in self.0.spares.lock().unwrap().drain(..) {
            super::remove_dir(&s.dir);
        }
    }

    fn launch(&self, args: &[String], dir: &std::path::Path) -> std::io::Result<Child> {
        launch::command(Tool::Ffmpeg, &self.0.ffmpeg, args)?
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    }

    /// Learn once whether this ffmpeg [`doubles_captions`].
    async fn ask_version(&self) {
        let sh = &self.0;
        sh.doubles_captions
            .get_or_init(|| async {
                let Ok(mut cmd) = launch::command(Tool::Ffmpeg, &sh.ffmpeg, &["-version"]) else {
                    return false;
                };
                let out = cmd.stdin(Stdio::null()).kill_on_drop(true).output();
                let out = tokio::time::timeout(Duration::from_secs(3), out).await;
                let text = match out {
                    Ok(Ok(o)) => String::from_utf8_lossy(&o.stdout).into_owned(),
                    _ => String::new(),
                };
                doubles_captions(&text)
            })
            .await;
    }

    #[cfg(test)]
    pub(crate) fn spares(&self) -> usize {
        self.0.spares.lock().unwrap().len()
    }

    /// Tuner encoders running now.
    fn encoders(&self) -> usize {
        self.0
            .inner
            .lock()
            .unwrap()
            .sessions
            .values()
            .filter(|s| crate::tuner::is_tuner_stream(&s.stream_id))
            .count()
    }

    /// Somebody asked for the session's playlist within `d`.
    pub fn polled_within(&self, session_id: &str, d: Duration) -> bool {
        let inner = self.0.inner.lock().unwrap();
        let s = inner.sessions.get(session_id);
        s.is_some_and(|s| s.last_seen.elapsed() <= d)
    }

    /// The pictures being made from `device`'s channels, for the status page.
    pub fn pictures(&self, device: &str) -> Vec<Picture> {
        let inner = self.0.inner.lock().unwrap();
        let mut v: Vec<Picture> = inner
            .sessions
            .values()
            .filter_map(|s| s.picture.clone())
            .filter(|p| p.device_id == device)
            .collect();
        v.sort_by_key(|p| p.channel);
        v
    }

    fn recipe(&self, info: StreamInfo, audio: Audio, encoders: usize) -> Recipe {
        let sh = &self.0;
        let cores = cpu_budget(&sh.cpu, encoders);
        let at_most = match *sh.too_dear.lock().unwrap() {
            Some((rung, until)) if until > Instant::now() => rung,
            _ => Rung::Full,
        };
        let height = info.video.map_or(1080, |v| v.height);
        Recipe {
            info,
            audio,
            doubles_captions: sh.doubles_captions.get().copied().unwrap_or(false),
            rung: match sh.tuner_height {
                0 => Rung::pick(cores, height, at_most),
                // Asked for: not second-guessed.
                _ => Rung::Full,
            },
            // The input is paced by the broadcast, so more threads do not cost
            // more CPU; they only shorten the burst at the start.
            threads: sh.encoder_threads,
            max_height: match sh.tuner_height {
                0 => sh.max_height,
                h => h.min(sh.max_height),
            },
        }
    }
}

/// An outcome as the history table knows it. Both of these are the same thing
/// there: the encoder was replaced by one with other settings.
fn recorded(outcome: &'static str) -> &'static str {
    match outcome {
        "too_slow" | "format" => "reencode",
        other => other,
    }
}

fn signal(child: &Child, sig: i32) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: kill(2) on our own child, not yet reaped (id() is None once
        // it was); no pointers involved.
        unsafe {
            libc::kill(pid as i32, sig);
        }
    }
    #[cfg(not(unix))]
    let _ = (child, sig);
}

/// The sound's layout when it comes soon enough, else what is known.
async fn describe(reader: &mut Reader) -> Option<StreamInfo> {
    let mut deadline: Option<Instant> = None;
    loop {
        if reader.hub().is_closed() {
            return None;
        }
        if let Some(info) = reader.hub().info() {
            let settled = info
                .audio
                .is_none_or(|a| a.codec != AudioCodec::Ac3 || a.channels > 0);
            let until = *deadline.get_or_insert_with(|| Instant::now() + AUDIO_WAIT);
            if settled || Instant::now() >= until {
                return Some(info);
            }
        }
        reader.hub().stirred(Duration::from_millis(100)).await;
    }
}

/// Everything after the session was registered: wait for the channel, launch,
/// watch, relaunch, clean up.
async fn supervise(
    remux: Remux,
    plan: Plan,
    mut reader: Reader,
    child_id: u64,
    mut rx: UnboundedReceiver<Sig>,
) {
    let sh = remux.0.clone();
    remux.ask_version().await;
    *sh.last_audio.lock().unwrap() = plan.audio;
    let hub = reader.hub().clone();
    let mut resume = false;
    let mut young_deaths = 0;
    loop {
        // Nothing to encode yet: only a stop matters.
        let info = tokio::select! {
            i = describe(&mut reader) => i,
            _ = rx.recv() => None,
        };
        let Some(info) = info else { break };
        let Some(start) = (tokio::select! {
            k = reader.start() => k,
            _ = rx.recv() => None,
        }) else {
            break;
        };
        // The picture format where it starts, not the newest: a change in between
        // comes along as an event.
        let info = StreamInfo {
            video: start.info.video,
            ..info
        };
        let mut recipe = remux.recipe(info, plan.audio, remux.encoders());
        {
            let mut recent = sh.recent.lock().unwrap();
            recent.retain(|r| *r != info);
            recent.insert(0, info);
            recent.truncate(RECENT_FORMATS);
        }
        let spawned = Instant::now();
        // The session's directory is still empty; the encoder keeps writing to
        // the one it was started in, under its new name.
        let waiting = (!resume)
            .then(|| remux.take_spare(&recipe))
            .flatten()
            .filter(|(s, _)| {
                let _ = std::fs::remove_dir(&plan.dir);
                let moved = std::fs::rename(&s.dir, &plan.dir).is_ok();
                if !moved {
                    let _ = std::fs::create_dir_all(&plan.dir);
                    super::remove_dir(&s.dir);
                }
                moved
            });
        let ready = waiting.is_some();
        let child = match waiting {
            Some((s, r)) => {
                recipe = r;
                Ok(s.child)
            }
            None => remux.launch(&recipe.args(MANIFEST, resume), &plan.dir),
        };
        if let Some(s) = (sh.inner.lock().unwrap().sessions).get_mut(&plan.session_id) {
            s.picture = Some(Picture::of(&hub, &recipe, sh.tuner_height != 0));
        }
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(session_id = plan.session_id, "ffmpeg error: {e}");
                break;
            }
        };
        tracing::info!(
            session_id = plan.session_id,
            rung = ?recipe.rung,
            copy = recipe.copies_video(),
            ready,
            channels = recipe.channels(),
            backlog_ms = hub.status().buffered_ms,
            "tuner encoder started"
        );
        let mut lines = BufReader::new(child.stderr.take().expect("stderr piped")).split(b'\n');
        let stdin = child.stdin.take().expect("stdin piped");
        let lag = Lag::default();
        let mut cpu_ticks = 0;
        let mut run = history::Run {
            resumed: resume,
            provider_sent: "video",
            ..Default::default()
        };
        let mut input_ms = 0;
        let mut progress = Instant::now();
        let mut judged = Instant::now() + JUDGE_AFTER;
        let mut first_look = Some(Instant::now() + FIRST_LOOK);
        let mut stopping: Option<Instant> = None;
        let mut end: Option<FeedEnd> = None;
        let mut stderr_open = true;
        let status = {
            let feeding = feed(
                stdin,
                &mut reader,
                &recipe,
                &lag,
                &plan.session_id,
                start.pts,
            );
            tokio::pin!(feeding);
            let mut check = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    st = child.wait() => break st,
                    e = &mut feeding, if end.is_none() => {
                        // ffmpeg has its end of input now and finishes the segment.
                        if !matches!(e, FeedEnd::Broken) {
                            stopping.get_or_insert(Instant::now() + sh.t.kill_grace);
                        }
                        end = Some(e);
                    }
                    line = lines.next_segment(), if stderr_open => {
                        let Ok(Some(raw)) = line else {
                            stderr_open = false;
                            continue;
                        };
                        let text = String::from_utf8_lossy(&raw);
                        let line = text.trim();
                        if SEG_OPEN_RE.is_match(line) {
                            progress = Instant::now();
                            let ms = spawned.elapsed().as_millis() as i64;
                            run.first_segment_ms.get_or_insert(ms);
                            run.segments += 1;
                            if run.segments == 2 {
                                run.first_listed_ms = Some(ms);
                                let opened_ms = run.first_segment_ms;
                                tracing::info!(session_id = plan.session_id, input_ms, opened_ms, ms, "first segment listed");
                            }
                        } else if !line.is_empty() {
                            if line.starts_with("Input #") {
                                input_ms = spawned.elapsed().as_millis() as u64;
                            }
                            tracing::debug!(session_id = plan.session_id, "{line}");
                        }
                    }
                    _ = check.tick() => {
                        if let Some(pid) = child.id() {
                            cpu_ticks = sh.cpu.child(pid, cpu_ticks);
                            sh.cpu.sample();
                        }
                        if stopping.is_some() {
                            continue;
                        }
                        let flowing = hub
                            .last_data()
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
                        if !flowing {
                            // The device is silent; the hub is on it.
                            progress = Instant::now();
                            judged = judged.max(Instant::now() + JUDGE_AFTER);
                        } else if progress.elapsed() >= STALL {
                            run.outcome = "stall";
                            tracing::warn!(session_id = plan.session_id, "no new segment; replacing ffmpeg");
                            let _ = child.start_kill();
                        } else if Instant::now() >= first_look.unwrap_or(judged) {
                            let behind = Duration::from_millis(lag.ms.load(Ordering::Relaxed));
                            let first = Duration::from_millis(lag.first_ms.load(Ordering::Relaxed));
                            let limit = match first_look.take() {
                                Some(_) => first.saturating_sub(FIRST_GAIN).max(FIRST_SLACK),
                                None => {
                                    judged = Instant::now() + Duration::from_secs(4);
                                    TOO_FAR_BEHIND
                                }
                            };
                            if behind > limit
                                && lag.way.load(Ordering::Relaxed) == STAY
                                && !recipe.copies_video()
                                && sh.tuner_height == 0
                                && let Some(next) = recipe.rung.cheaper()
                            {
                                tracing::warn!(
                                    session_id = plan.session_id,
                                    behind_ms = behind.as_millis() as u64,
                                    ?next,
                                    "the encoder cannot keep up; continuing with a cheaper picture"
                                );
                                *sh.too_dear.lock().unwrap() = Some((next, Instant::now() + SLOW_MEMORY));
                                run.outcome = "too_slow";
                                let way = if behind > first { NOW } else { NEXT_START };
                                lag.way.store(way, Ordering::Relaxed);
                            }
                        }
                    }
                    () = sleep_until(stopping.unwrap_or_else(Instant::now)), if stopping.is_some() => {
                        stopping = Some(Instant::now() + sh.t.kill_grace);
                        let _ = child.start_kill();
                    }
                    sig = rx.recv() => match sig {
                        Some(Sig::Term) | None => {
                            run.outcome = "stop";
                            signal(&child, SIGTERM);
                            stopping.get_or_insert(Instant::now() + sh.t.kill_grace);
                            if sig.is_none() {
                                let _ = child.start_kill();
                            }
                        }
                    },
                }
            }
        };
        let lived = spawned.elapsed();
        let stopped = run.outcome == "stop";
        let closed = matches!(end, Some(FeedEnd::Closed));
        if run.outcome.is_empty() {
            run.outcome = match end {
                Some(FeedEnd::Format(_)) => "format",
                Some(FeedEnd::Closed) => "eof",
                _ => "error",
            };
        }
        let on_purpose = matches!(end, Some(FeedEnd::Format(_) | FeedEnd::Cheaper(_)));
        if on_purpose || lived >= JUDGE_AFTER {
            young_deaths = 0;
        } else {
            young_deaths += 1;
        }
        let again = !stopped && !closed && young_deaths < MAX_YOUNG_DEATHS;
        tracing::info!(
            session_id = plan.session_id,
            code = status.as_ref().ok().and_then(|s| s.code()),
            lived_ms = lived.as_millis() as u64,
            outcome = run.outcome,
            again,
            "tuner encoder exited"
        );
        resume = std::fs::metadata(&plan.manifest_path).is_ok();
        if let Some(tx) = sh.history.get() {
            run.outcome = recorded(run.outcome);
            run.ended_ms = chrono::Utc::now().timestamp_millis();
            run.lived_ms = lived.as_millis() as i64;
            run.retry_spawned = again;
            let _ = tx.try_send(run);
        }
        if !again {
            break;
        }
        match end {
            Some(FeedEnd::Format(key) | FeedEnd::Cheaper(Some(key))) => reader.seek(key.offset),
            // What was fed is published, or lost with the process.
            _ => reader.next_start(),
        }
    }
    {
        let mut inner = sh.inner.lock().unwrap();
        inner.sessions.remove(&plan.session_id);
        inner.draining.remove(&child_id);
        inner.draining_tuner.remove(&child_id);
    }
    tracing::debug!(stream_id = plan.stream_id, "tuner session over");
    super::remove_dir(&plan.dir);
}

#[cfg(unix)]
use libc::SIGTERM;
#[cfg(not(unix))]
const SIGTERM: i32 = 0;

#[cfg(test)]
mod tests;
