//! iptvRemux.test.ts carried over. ffmpeg is a shell stub (`Fake`) that logs
//! its argv and runs a scripted behaviour, so the argv, watchdogs, relaunch,
//! dead-feed and cap paths run with no real ffmpeg and no network.

use super::*;
use crate::concurrency::{Acquire, Kind};
use crate::config::test_config;
use std::os::unix::fs::PermissionsExt;

/// Runs until SIGTERM, then exits 0 like ffmpeg finalizing its muxer. Each
/// SIGTERM leaves a `term.<pid>` file in the control dir. Like every snippet
/// with a trap, it touches `ready.<pid>` once the trap is set, so a test can
/// wait for it (`R::armed`) instead of signalling a shell that would still die
/// of the signal.
pub(crate) const LIVE: &str = r#"trap 'touch "$c/term.$$"; kill $! 2>/dev/null; exit 0' TERM
sleep 20 >/dev/null 2>&1 &
touch "$c/ready.$$"
wait
"#;

/// Runs like LIVE, and reports one more opened segment each time it is sent
/// SIGUSR1. A test that moves the clock uses it to keep the session's own
/// watchdogs fed: they end a session with no first segment in 18 s, or no new
/// one in 12 s.
pub(crate) const BEATS: &str = r#"n=4
trap 'touch "$c/term.$$"; kill $! 2>/dev/null; exit 0' TERM
trap "printf \"Opening 'seg_%05d.ts' for writing\\n\" \"\$n\" >&2; n=\$((n+1))" USR1
sleep 20 >/dev/null 2>&1 &
touch "$c/ready.$$"
while kill -0 $! 2>/dev/null; do wait; done
"#;

/// Writes a four-segment playlist, then runs like LIVE.
pub(crate) const SEGS: &str = r#"echo 'Stream mapping:' >&2
for i in 0 1 2 3; do printf 'seg%s' "$i" > "seg_0000$i.ts"; done
printf '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-DISCONTINUITY\n#EXTINF:2.0,\nseg_00000.ts\n#EXTINF:2.0,\nseg_00001.ts\n#EXTINF:2.0,\nseg_00002.ts\n#EXTINF:2.0,\nseg_00003.ts\n' > index.m3u8
"#;

/// Exits 0 a beat after SIGTERM, so a test can watch it drain.
const SLOW_TERM: &str = r#"trap 'kill $! 2>/dev/null; sleep 0.3; exit 0' TERM
sleep 20 >/dev/null 2>&1 &
touch "$c/ready.$$"
wait
"#;

const OUTPUT: &str = "echo \"Output #0, hls, to 'index.m3u8':\" >&2\n";

/// A stub ffmpeg in a temp dir. `run` is sourced on a session's first launch,
/// `again` (when set) on its relaunches. `$c` is the control dir. A launch
/// joins `order` only after its argv and cwd files are complete.
pub(crate) struct Fake {
    pub dir: tempfile::TempDir,
}

impl Fake {
    pub fn new(run: &str) -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let c = dir.path().join("ctl");
        std::fs::create_dir_all(&c).unwrap();
        std::fs::create_dir_all(dir.path().join("tmp")).unwrap();
        std::fs::write(c.join("run"), run).unwrap();
        let bin = dir.path().join("ffmpeg");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\nc='{}'\n\
                 for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$c/argv.$$\"\n\
                 pwd -P > \"$c/cwd.$$\"\n\
                 echo $$ >> \"$c/order\"\n\
                 if [ -f .launched ] && [ -f \"$c/again\" ]; then . \"$c/again\"; else touch .launched; . \"$c/run\"; fi\n",
                c.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Linux: a thread forking while the stub was open for writing makes
        // exec fail ETXTBSY until that child execs. One clean exec settles it.
        for _ in 0..100 {
            match std::process::Command::new(&bin).arg("--probe").status() {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                r => {
                    assert!(r.unwrap().success());
                    break;
                }
            }
        }
        Fake { dir }
    }

    pub fn again(&self, snippet: &str) {
        std::fs::write(self.ctl().join("again"), snippet).unwrap();
    }

    fn ctl(&self) -> PathBuf {
        self.dir.path().join("ctl")
    }

    pub fn pids(&self) -> Vec<String> {
        std::fs::read_to_string(self.ctl().join("order"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    /// Every launch's argv, in launch order.
    pub fn argvs(&self) -> Vec<Vec<String>> {
        self.pids()
            .iter()
            .map(|p| {
                std::fs::read_to_string(self.ctl().join(format!("argv.{p}")))
                    .unwrap_or_default()
                    .lines()
                    .map(String::from)
                    .collect()
            })
            .collect()
    }

    pub fn cwd(&self, pid: &str) -> String {
        std::fs::read_to_string(self.ctl().join(format!("cwd.{pid}")))
            .unwrap()
            .trim()
            .into()
    }

    pub fn terms(&self) -> usize {
        std::fs::read_dir(self.ctl())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("term.")
            })
            .count()
    }

    pub fn pairs(&self) -> Vec<(String, String)> {
        vec![
            (
                "IPTV_FFMPEG_BIN".into(),
                self.dir.path().join("ffmpeg").display().to_string(),
            ),
            (
                "IPTV_REMUX_TMP_DIR".into(),
                self.dir.path().join("tmp").display().to_string(),
            ),
        ]
    }
}

/// Polls `cond` every 20 ms; panics after 5 s.
pub(crate) async fn until(what: &str, cond: impl FnMut() -> bool) {
    until_within(Duration::from_secs(5), what, cond).await;
}

async fn until_within(limit: Duration, what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub(crate) struct R {
    pub remux: Remux,
    pub tracker: Arc<Tracker>,
    pub dead: Arc<DeadFeeds>,
    pub fake: Fake,
}

/// Creds testuser/secret123, a cap of 10 unless `extra` lowers it.
pub(crate) fn remux_with(fake: Fake, extra: &[(&str, &str)], t: Timings) -> R {
    let pairs = fake.pairs();
    let mut all: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    all.extend([
        ("XTREAM_HOST", "http://127.0.0.1:9"),
        ("XTREAM_USERNAME", "testuser"),
        ("XTREAM_PASSWORD", "secret123"),
        ("IPTV_MAX_UPSTREAM_CONNECTIONS", "10"),
        ("IPTV_EARLY_START", "1"),
    ]);
    all.extend_from_slice(extra);
    let config = test_config(&all);
    let tracker = Arc::new(Tracker::new(10, 30_000));
    let dead = Arc::new(DeadFeeds::default());
    let egress = Egress::start(&config.xtream_host);
    let remux = Remux::with_timings(&config, tracker.clone(), dead.clone(), egress, t);
    R {
        remux,
        tracker,
        dead,
        fake,
    }
}

fn r(run: &str) -> R {
    remux_with(Fake::new(run), &[], Timings::default())
}

/// Exercise a proven stream's recovery without waiting for real-time deadlines.
pub(crate) fn proven() -> Timings {
    Timings {
        relaunch_floor: Duration::ZERO,
        stall: Duration::from_millis(200),
        ..Timings::default()
    }
}

impl Remux {
    /// Ten minutes of delivery without a pause.
    pub(crate) fn earn(&self, stream_id: &str) {
        for _ in 0..200 {
            self.note_gap(stream_id, Duration::from_secs(3));
        }
    }
}

impl R {
    fn start(&self, stream_id: &str, sub: &str) -> Option<Started> {
        self.remux
            .start(stream_id, sub, "https://x/y.ts", false)
            .unwrap()
    }
    fn ids(&self) -> Vec<String> {
        self.remux
            .list()
            .into_iter()
            .map(|s| s.session_id)
            .collect()
    }
    /// The stub has run `n` times and recorded each launch's argv and cwd.
    /// Its scripted behaviour may not have started: see `armed`.
    async fn launched(&self, n: usize) {
        until(&format!("{n} launches"), || self.fake.pids().len() >= n).await;
    }
    /// The `n`th launch has set its SIGTERM trap. Wait for this before a stop
    /// whose test needs the trap to run.
    async fn armed(&self, n: usize) {
        self.launched(n).await;
        let ready = self
            .fake
            .ctl()
            .join(format!("ready.{}", self.fake.pids()[n - 1]));
        until(&format!("launch {n} to set its trap"), || ready.exists()).await;
    }
    async fn gone(&self, id: &str) {
        until("session gone", || !self.remux.is_active(id)).await;
    }
}

fn flag<'a>(argv: &'a [String], name: &str) -> &'a str {
    let i = argv.iter().position(|a| a == name).unwrap();
    &argv[i + 1]
}

#[tokio::test]
async fn starting_polling_and_stopping_each_count_as_viewer_activity() {
    let r = r(LIVE);
    let t0 = r.remux.last_viewer_activity();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let s = r.start("11", "plex:test").unwrap();
    let t1 = r.remux.last_viewer_activity();
    assert!(t1 > t0);
    tokio::time::sleep(Duration::from_millis(5)).await;
    r.remux.heartbeat(&s.session_id);
    let t2 = r.remux.last_viewer_activity();
    assert!(t2 > t1);
    tokio::time::sleep(Duration::from_millis(5)).await;
    r.remux.stop(&s.session_id, "manual");
    assert!(r.remux.last_viewer_activity() > t2);
}

#[tokio::test]
async fn the_copy_argv_is_exact_and_runs_in_the_session_dir() {
    let r = r(LIVE);
    let s = r.start("10", "plex:test").unwrap();
    assert!(
        s.session_id.starts_with("remux:10:plex_test:"),
        "{}",
        s.session_id
    );
    assert!(s.manifest_path.ends_with("index.m3u8"));
    r.launched(1).await;
    let proxy = flag(&r.fake.argvs()[0], "-http_proxy").to_string();
    assert!(proxy.starts_with("http://127.0.0.1:"), "{proxy}");
    let expected: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "info",
        "-nostats",
        "-nostdin",
        "-protocol_whitelist",
        "file,http,https,tcp,tls,crypto,httpproxy",
        "-http_proxy",
        &proxy,
        "-fflags",
        "+discardcorrupt+genpts",
        "-dts_delta_threshold",
        "1",
        "-probesize",
        "10M",
        "-analyzeduration",
        "10M",
        "-rw_timeout",
        "15000000",
        "-user_agent",
        "IPTVSmarters",
        "-i",
        "https://x/y.ts",
        "-c:v",
        "copy",
        "-copytb",
        "1",
        "-bsf:v",
        &video_clock_filter(),
        "-c:a",
        "aac",
        "-ac",
        "2",
        "-b:a",
        "160k",
        "-af",
        "aresample=async=1:min_hard_comp=0.020",
        "-avoid_negative_ts",
        "make_zero",
        "-max_muxing_queue_size",
        "1024",
        "-f",
        "hls",
        "-hls_time",
        "2",
        "-hls_list_size",
        "40",
        "-hls_flags",
        "delete_segments+append_list+omit_endlist",
        "-hls_segment_filename",
        "seg_%05d.ts",
        &s.manifest_path.display().to_string(),
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(r.fake.argvs()[0], expected);
    let pid = r.fake.pids()[0].clone();
    assert_eq!(
        r.fake.cwd(&pid),
        std::fs::canonicalize(&s.dir).unwrap().display().to_string()
    );

    // A channel that has earned it differs in the probe and the flag that
    // turns the short opening segments on, and in nothing else.
    r.remux.earn("12");
    let s = r.start("12", "plex:test").unwrap();
    r.launched(2).await;
    let mut early = expected.clone();
    early[8] = flag(&r.fake.argvs()[1], "-http_proxy").to_string();
    early[16] = "1M".into();
    let n = early.len();
    early[n - 4] = "delete_segments+omit_endlist".into();
    early.splice(n - 3..n - 3, ["-hls_init_time", "1"].map(String::from));
    let n = early.len();
    early[n - 1] = s.manifest_path.display().to_string();
    assert_eq!(r.fake.argvs()[1], early);
    // A pause takes it away again.
    r.remux.note_gap("12", Duration::from_secs(6));
    r.start("12", "plex:other").unwrap();
    r.launched(3).await;
    assert_eq!(r.fake.argvs()[2][16], "10M");

    // As shipped, earning it changes nothing.
    let off = remux_with(
        Fake::new(LIVE),
        &[("IPTV_EARLY_START", "")],
        Timings::default(),
    );
    off.remux.earn("12");
    let s = off.start("12", "plex:test").unwrap();
    off.launched(1).await;
    let mut today = expected;
    today[8] = flag(&off.fake.argvs()[0], "-http_proxy").to_string();
    let n = today.len();
    today[n - 1] = s.manifest_path.display().to_string();
    assert_eq!(off.fake.argvs()[0], today);
}

/// The feed fails once on a channel that had earned an early start: the retry
/// and every later start that day are full ones.
#[tokio::test]
async fn the_first_failure_takes_an_early_start_away() {
    let r = remux_with(
        Fake::new(&format!(
            "{OUTPUT}echo \"Opening 'seg_00000.ts' for writing\" >&2\n{LIVE}"
        )),
        &[],
        proven(),
    );
    r.fake.again(LIVE);
    r.remux.earn("80");
    let s = r.start("80", "plex:test").unwrap();
    r.launched(2).await;
    assert_eq!(flag(&r.fake.argvs()[0], "-analyzeduration"), "1M");
    assert_eq!(flag(&r.fake.argvs()[1], "-analyzeduration"), "10M", "retry");
    assert!(r.remux.full_start("80").is_some());
    r.remux.stop(&s.session_id, "test");

    // A feed that closes, and one the viewer leaves.
    let r = remux_with(Fake::new("exit 0\n"), &[], Timings::default());
    r.remux.earn("81");
    let s = r.start("81", "plex:test").unwrap();
    r.gone(&s.session_id).await;
    assert_eq!(r.remux.full_start("81"), Some(0.0));
    let r = remux_with(Fake::new(LIVE), &[], Timings::default());
    r.remux.earn("82");
    let s = r.start("82", "plex:test").unwrap();
    r.launched(1).await;
    r.remux.stop(&s.session_id, "test");
    r.gone(&s.session_id).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(r.remux.full_start("82"), None, "leaving is not a failure");
}

#[tokio::test]
async fn reencode_uses_libx264_with_the_env_governed_preset_threads_and_height() {
    let r = remux_with(
        Fake::new(LIVE),
        &[
            ("IPTV_REENCODE_PRESET", "ultrafast"),
            ("IPTV_REENCODE_THREADS", "3"),
            ("IPTV_REENCODE_MAX_HEIGHT", "720"),
        ],
        Timings::default(),
    );
    r.remux
        .start("51", "plex:test", "https://x/z.ts", true)
        .unwrap();
    r.launched(1).await;
    let argv = &r.fake.argvs()[0];
    let at = argv.iter().position(|a| a == "-c:v").unwrap();
    assert_eq!(
        argv[at..at + 14],
        [
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "48",
            "-force_key_frames",
            "expr:gte(t,n_forced*2)",
            "-threads",
            "3",
            "-vf",
            "scale=-2:min(720\\,ih)",
        ]
    );
    assert!(!argv.contains(&"copy".to_string()));
}

#[tokio::test]
async fn a_non_h264_input_marks_the_channel_and_kills_the_copy_session() {
    let r = r(&format!(
        "echo '  Stream #0:0[0x100]: Video: hevc (Main), yuv420p(tv), 1920x1080' >&2\n{LIVE}"
    ));
    assert!(!r.remux.needs_reencode("60"));
    let s = r.start("60", "plex:test").unwrap();
    r.gone(&s.session_id).await;
    assert!(r.remux.needs_reencode("60"));
    assert_eq!(r.fake.terms(), 0, "SIGKILL, not SIGTERM");
    assert!(!r.dead.is_dead("60"));
    assert_eq!(r.fake.argvs().len(), 1, "no in-place relaunch");
}

#[tokio::test]
async fn an_h264_input_stays_on_the_copy_path() {
    let r = r(&format!(
        "echo '  Stream #0:0[0x100]: Video: h264 (High), yuv420p, 1920x1080' >&2\n{LIVE}"
    ));
    let s = r.start("61", "plex:test").unwrap();
    r.launched(1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(r.remux.is_active(&s.session_id));
    assert!(!r.remux.needs_reencode("61"));
}

const STORM_LINE: &str = "[aist#0:1/aac @ 0x1] timestamp discontinuity (stream id=257): -170333, new offset= -92290242500";

fn storm_lines(n: u32) -> String {
    (0..n)
        .map(|_| format!("echo '{STORM_LINE}' >&2\n"))
        .collect()
}

#[tokio::test]
async fn a_corrected_clock_jump_does_not_kill_a_working_stream() {
    // FFmpeg reports its new offset even when the correction succeeded.
    let fake = Fake::new(&format!(
        "{OUTPUT}echo \"Opening 'seg_00000.ts' for writing\" >&2\n\
         echo '[aist#0:1/aac] timestamp discontinuity (stream id=257): 95140931356, new offset= -95140931356' >&2\n\
         {}\
         sleep 0.1\n\
         echo \"Opening 'seg_00001.ts' for writing\" >&2\n\
         touch continued\n{LIVE}",
        storm_lines(TS_STORM_LINES)
    ));
    let r = remux_with(fake, &[], Timings::default());
    let s = r.start("65", "plex:test").unwrap();
    until("the original stream to continue or stop", || {
        s.dir.join("continued").exists() || !r.remux.is_active(&s.session_id)
    })
    .await;
    assert!(
        r.remux.is_active(&s.session_id),
        "aborted a corrected stream"
    );
    assert_eq!(r.fake.argvs().len(), 1);
    r.remux.stop(&s.session_id, "test");
}

#[tokio::test]
async fn a_storm_without_progress_on_a_proven_dial_relaunches_in_place_with_discont_start() {
    let fake = Fake::new(&format!("{OUTPUT}{}{LIVE}", storm_lines(TS_STORM_LINES)));
    fake.again(LIVE);
    let r = remux_with(fake, &[], proven());
    let s = r.start("61", "plex:test").unwrap();
    r.armed(2).await;
    let argvs = r.fake.argvs();
    assert_eq!(
        flag(&argvs[0], "-hls_flags"),
        "delete_segments+append_list+omit_endlist"
    );
    assert_eq!(
        flag(&argvs[1], "-hls_flags"),
        "delete_segments+append_list+omit_endlist+discont_start"
    );
    assert_eq!(
        argvs[1].last().unwrap(),
        &s.manifest_path.display().to_string()
    );
    let pids = r.fake.pids();
    assert_eq!(r.fake.cwd(&pids[0]), r.fake.cwd(&pids[1]));
    // Our kill, not a provider EOF: no strike, same session, dir kept.
    assert!(!r.dead.is_dead("61"));
    assert_eq!(r.ids(), vec![s.session_id.clone()]);
    assert!(s.dir.exists());
    // The relaunched child is the session's child now: a stop reaches it.
    r.remux.stop(&s.session_id, "manual");
    until("the relaunched child got SIGTERM", || r.fake.terms() == 1).await;
}

#[tokio::test]
async fn a_storm_without_progress_on_a_young_dial_ends_the_session() {
    let fake = Fake::new(&format!("{}{LIVE}", storm_lines(TS_STORM_LINES)));
    let r = remux_with(
        fake,
        &[],
        Timings {
            stall: Duration::from_millis(200),
            ..Timings::default()
        },
    );
    let s = r.start("62", "plex:test").unwrap();
    r.gone(&s.session_id).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(r.fake.argvs().len(), 1);
    until("dir removed", || !s.dir.exists()).await;
}

#[tokio::test]
async fn one_jump_over_an_hour_without_progress_relaunches_in_place() {
    let fake = Fake::new(&format!(
        "{OUTPUT}echo '[vist#0:0/h264 @ 0x1] timestamp discontinuity (stream id=256): 300000000, new offset= -300000000' >&2\n\
         echo '[vist#0:0/h264 @ 0x1] timestamp discontinuity (stream id=256): -551098765432, new offset= 551098765432' >&2\n{LIVE}"
    ));
    fake.again(LIVE);
    let r = remux_with(fake, &[], proven());
    let s = r.start("63", "plex:test").unwrap();
    r.launched(2).await;
    assert!(!r.dead.is_dead("63"));
    assert_eq!(r.ids(), vec![s.session_id]);
    assert_eq!(
        flag(&r.fake.argvs()[1], "-hls_flags"),
        "delete_segments+append_list+omit_endlist+discont_start"
    );
}

/// A copy session whose provider switched codec on the open connection:
/// ffmpeg keeps cutting segments, its H.264 parser rejects every packet, and
/// the segments it publishes (`decodes`: the stub's answer to the one-frame
/// check of a closed segment) hold no H.264 picture.
fn codec_switch(trigger: &str, decodes: bool) -> Fake {
    let check = if decodes {
        "echo '0,          0,          0,        1,    86400, 0x00000000'; exit 0"
    } else {
        "exit 1"
    };
    let segs: String = (1..=6)
        .map(|i| {
            format!(
                "printf x > seg_0000{i}.ts\necho \"[hls @ 0x1] Opening 'seg_0000{i}.ts' for writing\" >&2\nsleep 0.1\n"
            )
        })
        .collect();
    let fake = Fake::new(&format!(
        "case \"$*\" in *-frames:v*) {check};; esac\n\
         echo '  Stream #0:0[0x100]: Video: h264 (High), yuv420p, 320x180' >&2\n\
         {OUTPUT}printf x > seg_00000.ts\n\
         echo \"[hls @ 0x1] Opening 'seg_00000.ts' for writing\" >&2\n\
         {trigger}{segs}{LIVE}"
    ));
    fake.again(&format!(
        "case \"$*\" in *-frames:v*) {check};; esac\n{LIVE}"
    ));
    fake
}

fn parser_lines(n: u32) -> String {
    let line = "[NULL @ 0x1] non-existing PPS 3 referenced";
    (0..n).map(|_| format!("echo '{line}' >&2\n")).collect()
}

/// The remux launches only: not the one-frame checks of published segments.
fn remuxes(fake: &Fake) -> Vec<Vec<String>> {
    fake.argvs()
        .into_iter()
        .filter(|a| a.iter().any(|x| x == "hls"))
        .collect()
}

#[tokio::test]
async fn a_copy_session_whose_segments_stop_decoding_is_relaunched_in_place_as_a_reencode() {
    // Sim seed 69: H.264 320x180 became MPEG-2 640x360 mid-stream. Segments
    // kept appearing, so the clock storm's progress watch was satisfied and
    // the session served undecodable segments until the viewer left.
    for trigger in [storm_lines(TS_STORM_LINES), parser_lines(TS_STORM_LINES)] {
        let r = remux_with(codec_switch(&trigger, false), &[], Timings::default());
        let s = r.start("66", "plex:test").unwrap();
        until("a relaunch", || remuxes(&r.fake).len() == 2).await;
        let runs = remuxes(&r.fake);
        assert_eq!(flag(&runs[0], "-c:v"), "copy");
        assert_eq!(flag(&runs[1], "-c:v"), "libx264");
        assert_eq!(
            flag(&runs[1], "-hls_flags"),
            "delete_segments+append_list+omit_endlist+discont_start"
        );
        assert_eq!(flag(&runs[0], "-i"), flag(&runs[1], "-i"));
        // The viewer's session, playlist and provider slot carry over.
        assert_eq!(r.ids(), vec![s.session_id.clone()]);
        assert_eq!(
            runs[1].last().unwrap(),
            &s.manifest_path.display().to_string()
        );
        assert!(!r.dead.is_dead("66"));
        // Only a closed segment is read, from the session's own directory.
        let checks: Vec<_> = r
            .fake
            .argvs()
            .into_iter()
            .filter(|a| a.iter().any(|x| x == "-frames:v"))
            .collect();
        assert!(!checks.is_empty());
        for c in &checks {
            let input = std::path::Path::new(flag(c, "-i"));
            assert_eq!(input.parent().unwrap(), s.dir);
            assert!(crate::remux_map::is_seg_file(
                input.file_name().unwrap().to_str().unwrap()
            ));
            assert_eq!(flag(c, "-protocol_whitelist"), "file");
        }
        // A re-encode decodes whatever arrives: nothing is checked again.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(remuxes(&r.fake).len(), 2);
        r.remux.stop(&s.session_id, "test");
        r.gone(&s.session_id).await;
    }
}

/// A short probe that misses a track of the new codec throws its launch and
/// the playlist away. This viewer is already playing from that playlist.
#[tokio::test]
async fn an_early_channel_whose_codec_changed_is_relaunched_with_the_long_probe() {
    let fake = codec_switch(&parser_lines(TS_STORM_LINES), false);
    let r = remux_with(fake, &[], Timings::default());
    r.remux.earn("66");
    let s = r.start("66", "plex:test").unwrap();
    until("a relaunch", || remuxes(&r.fake).len() == 2).await;
    let runs = remuxes(&r.fake);
    assert_eq!(flag(&runs[0], "-analyzeduration"), "1M");
    assert_eq!(flag(&runs[1], "-analyzeduration"), "10M");
    r.remux.stop(&s.session_id, "test");
    r.gone(&s.session_id).await;
}

#[tokio::test]
async fn a_storm_on_a_copy_session_whose_segments_still_decode_changes_nothing() {
    for trigger in [storm_lines(TS_STORM_LINES), parser_lines(TS_STORM_LINES)] {
        let r = remux_with(codec_switch(&trigger, true), &[], Timings::default());
        let s = r.start("67", "plex:test").unwrap();
        until("a segment check", || {
            r.fake
                .argvs()
                .iter()
                .any(|a| a.iter().any(|x| x == "-frames:v"))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(r.remux.is_active(&s.session_id));
        assert_eq!(remuxes(&r.fake).len(), 1);
        r.remux.stop(&s.session_id, "test");
        r.gone(&s.session_id).await;
    }
}

#[tokio::test]
async fn recovery_a_busy_input_without_a_first_segment_cannot_hold_the_slot_forever() {
    // A live socket can keep passing the per-read timeout without ever
    // yielding usable video. Even the output header is not a segment.
    let r = r(&format!("{OUTPUT}{LIVE}"));
    let dialed = Instant::now();
    let s = r.start("74", "plex:test").unwrap();
    // The supervisor reads the spawn time on its first poll. Let it run
    // now: a stub that is already up would let `launched` return without
    // yielding, and the clock would move before the limit was set.
    tokio::task::yield_now().await;
    r.launched(1).await;
    tokio::time::pause();
    // The limit runs from the spawn, and the launch above took real time
    // (seconds on a busy machine). Go to 15 s after the dial, not to 15 s
    // after whenever the stub came up.
    let at = dialed + Duration::from_secs(15);
    tokio::time::advance(at.saturating_duration_since(Instant::now())).await;
    tokio::task::yield_now().await;
    assert!(
        r.remux.is_active(&s.session_id),
        "cut off a slow first playlist"
    );
    r.remux.heartbeat(&s.session_id);
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    r.gone(&s.session_id).await;
    assert_eq!(r.remux.live_upstream_count(), 0);
    assert_eq!(r.fake.argvs().len(), 1, "redialed without a waiting viewer");
    assert!(
        !r.dead.is_dead("74"),
        "a timeout is not an off-air placeholder"
    );
    assert_eq!(
        r.remux.healthy_first(["74", "75"].into_iter()),
        ["75", "74"]
    );
}

#[tokio::test]
async fn only_the_feeds_own_failure_moves_it_behind_its_siblings() {
    let hevc = format!("echo '  Stream #0:0: Video: hevc (Main)' >&2\n{LIVE}");
    for (script, stop, order) in [
        ("exit 1\n", false, ["2", "1"]),
        (LIVE, true, ["1", "2"]),
        (hevc.as_str(), false, ["1", "2"]),
        (
            "echo \"Opening 'seg_00000.ts' for writing\" >&2\nexit 1\n",
            false,
            ["1", "2"],
        ),
    ] {
        let r = r(script);
        let s = r.start("1", "plex:test").unwrap();
        r.launched(1).await;
        if stop {
            r.remux.stop(&s.session_id, "test");
        }
        r.gone(&s.session_id).await;
        until("the child to exit", || r.remux.draining_count() == 0).await;
        assert_eq!(
            r.remux.healthy_first(["1", "2"].into_iter()),
            order,
            "{script}"
        );
    }
}

/// Publishes nine segments whose sizes go round in threes, as ffmpeg cuts a
/// six-second clip on repeat, from the given input tracks; then `end`.
fn clip_on_repeat(tracks: &str, mapped: &str, end: &str) -> String {
    format!(
        r#"echo "Input #0, mpegts, from 'x':" >&2
{tracks}{OUTPUT}echo 'Stream mapping:' >&2
{mapped}printf '#EXTM3U\n' > index.m3u8
for i in 0 1 2 3 4 5 6 7 8; do
  head -c $((500 + i % 3 * 188)) /dev/zero > "seg_0000$i.ts"
  printf '#EXTINF:2.0,\nseg_0000%s.ts\n' "$i" >> index.m3u8
  echo "Opening 'seg_0000$((i + 1)).ts' for writing" >&2
done
{end}"#
    )
}

const PICTURE: &str = "echo '  Stream #0:0[0x100]: Video: h264 (High)' >&2\n";
const PICTURE_USED: &str = "echo '  Stream #0:0 -> #0:0 (copy)' >&2\n";

#[tokio::test]
async fn a_feed_stuck_on_one_silent_clip_gives_way_to_its_sibling() {
    let r = r(&clip_on_repeat(PICTURE, PICTURE_USED, LIVE));
    let s = r.start("80", "plex:test").unwrap();
    r.remux.set_others(&s.session_id, vec!["81".into()]);
    r.gone(&s.session_id).await;
    assert_eq!(r.fake.argvs().len(), 1, "no relaunch on the same feed");
    assert_eq!(
        r.remux.healthy_first(["80", "81"].into_iter()),
        ["81", "80"]
    );
    assert!(!r.dead.is_dead("80"), "it can still be dialed");
}

#[tokio::test]
async fn a_stuck_feed_is_left_alone_when_its_siblings_failed_too() {
    let r = r(&clip_on_repeat(PICTURE, PICTURE_USED, "exit 1\n"));
    r.dead.fail("81");
    let s = r.start("80", "plex:test").unwrap();
    r.remux.set_others(&s.session_id, vec!["81".into()]);
    r.gone(&s.session_id).await;
    assert!(!r.dead.is_failing("80"));
}

#[tokio::test]
async fn repeating_segments_with_sound_are_not_a_stuck_feed() {
    let sound = "echo '  Stream #0:1[0x101]: Audio: aac (LC), 48000 Hz, stereo' >&2\n";
    let used = "echo '  Stream #0:1 -> #0:1 (aac (native) -> aac (native))' >&2\n";
    let r = r(&clip_on_repeat(
        &format!("{PICTURE}{sound}"),
        &format!("{PICTURE_USED}{used}"),
        "exit 1\n",
    ));
    let s = r.start("82", "plex:test").unwrap();
    r.remux.set_others(&s.session_id, vec!["83".into()]);
    r.gone(&s.session_id).await;
    assert!(!r.dead.is_failing("82"));
}

#[tokio::test]
async fn a_muxer_that_stops_cutting_segments_is_relaunched_in_place() {
    let segs: String = (1..=3)
        .map(|i| {
            format!(
                "printf x > seg_0000{i}.ts\necho \"[hls @ 0x1] Opening 'seg_0000{i}.ts' for writing\" >&2\nsleep 0.1\n"
            )
        })
        .collect();
    let fake = Fake::new(&format!("{OUTPUT}{segs}{LIVE}"));
    fake.again(LIVE);
    let t = Timings {
        stall: Duration::from_millis(400),
        ..proven()
    };
    // These short fixture values also occur in "Output" and "Opening".
    // Redaction of logged text must not disable either progress signal.
    let r = remux_with(
        fake,
        &[("XTREAM_USERNAME", "u"), ("XTREAM_PASSWORD", "p")],
        t,
    );
    let s = r.start("64", "plex:test").unwrap();
    r.launched(2).await;
    assert_eq!(r.ids(), vec![s.session_id.clone()]);
    // The relaunch cut no segment, so its watchdog never armed: no third launch.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(r.fake.argvs().len(), 2);
}

#[test]
fn the_probe_counts_a_storm_inside_its_window_and_one_jump_over_an_hour() {
    let now = Instant::now();
    let w = Duration::from_secs(10);
    let line = "x timestamp discontinuity (stream id=257): -170333, new offset= -1";
    let mut p = Probe::new(false, true, w);
    for _ in 0..TS_STORM_LINES - 1 {
        assert_eq!(p.line(line, now), Verdict::Log { arm_stall: false });
    }
    // The window lapsed: the count restarts instead of tripping.
    let later = now + w + Duration::from_millis(1);
    for _ in 0..TS_STORM_LINES - 1 {
        assert_eq!(p.line(line, later), Verdict::Log { arm_stall: false });
    }
    assert!(
        matches!(p.line(line, later), Verdict::WatchClock(r) if r.starts_with("timestamp-discontinuity storm"))
    );

    let mut p = Probe::new(false, true, w);
    let jump = |us: &str| format!("x timestamp discontinuity (stream id=256): {us}, new offset= 1");
    assert_eq!(
        p.line(&jump("3600000000"), now),
        Verdict::Log { arm_stall: false }
    );
    assert!(
        matches!(p.line(&jump("-3600000001"), now), Verdict::WatchClock(r) if r.contains("over an hour"))
    );
}

/// The verdict that ends a launch, reading what ffmpeg 6.1 printed after a
/// one-second probe.
fn judged(reencode: bool, patient: bool, streams: &[&str]) -> Option<Verdict> {
    let mut p = Probe::new(reencode, patient, Duration::from_secs(10));
    let input = "Input #0, mpegts, from 'https://x/1.ts':";
    let mapping = ["Stream mapping:"];
    [input]
        .iter()
        .chain(streams)
        .chain(&mapping)
        .map(|l| p.line(l, Instant::now()))
        .find(|v| !matches!(v, Verdict::Log { .. }))
}

#[test]
fn a_short_probe_that_misses_a_track_asks_for_the_long_one() {
    let video = "  Stream #0:0[0x100]: Video: h264 (High) ([27][0][0][0] / 0x001B), yuv420p(progressive), 768x432 [SAR 1:1 DAR 16:9], 30 fps";
    let audio = "  Stream #0:1[0x101]: Audio: aac (LC) ([15][0][0][0] / 0x000F), 48000 Hz, stereo, fltp, 98 kb/s";
    let late_audio = "  Stream #0:1[0x101]: Audio: aac ([15][0][0][0] / 0x000F), 0 channels";
    // Copying H.264 needs no picture size: its headers travel in the stream.
    let late_h264 =
        "  Stream #0:0[0x100]: Video: h264 ([27][0][0][0] / 0x001B), none, 25 fps, 25 tbr, 90k tbn";
    let unknown = "  Stream #0:0[0x100]: Video: none, 90k tbn";
    assert_eq!(judged(false, false, &[video, audio]), None);
    assert_eq!(judged(false, false, &[late_h264, audio]), None);
    for missing in [
        &[video, late_audio][..],
        &[video],
        &[audio],
        &[unknown, audio],
    ] {
        assert_eq!(judged(false, false, missing), Some(Verdict::Patient));
    }
    // Nor does encoding: the decoder learns it from the first keyframe.
    assert_eq!(judged(true, false, &[late_h264, audio]), None);
    // The long probe's answer is final: a silent channel plays.
    assert_eq!(judged(false, true, &[video]), None);
}

#[tokio::test]
async fn a_late_track_costs_one_longer_probe_and_is_remembered() {
    let fake = Fake::new(&format!(
        "case \"$*\" in *'-analyzeduration 1M'*) \
         echo \"Input #0, mpegts, from 'x':\" >&2\n\
         echo '  Stream #0:0[0x100]: Video: h264 (High), yuv420p, 768x432, 30 fps' >&2\n\
         printf '#EXTINF:1.0,\nseg_00000.ts\n' > index.m3u8\nsleep 0.2\n\
         echo 'Stream mapping:' >&2;; esac\n{LIVE}"
    ));
    fake.again(LIVE);
    let r = remux_with(fake, &[], proven());
    r.remux.earn("77");
    let s = r.start("77", "plex:test").unwrap();
    until("a segment is listed", || s.manifest_path.exists()).await;
    assert!(!r.remux.is_settled(&s.session_id), "listed, not yet judged");
    r.launched(2).await;
    assert_eq!(r.ids(), vec![s.session_id.clone()], "same session and slot");
    assert!(!r.dead.is_dead("77"));
    let probes = |argv: &[String]| {
        let i = argv.iter().position(|a| a == "-analyzeduration").unwrap();
        argv[i + 1].clone()
    };
    until("the second launch is settled", || {
        r.remux.is_settled(&s.session_id)
    })
    .await;
    assert!(!s.manifest_path.exists(), "the first launch's playlist");
    let argvs = r.fake.argvs();
    assert_eq!(probes(&argvs[0]), "1M");
    assert_eq!(probes(&argvs[1]), "10M");
    // Nothing had been published, so this is still a first launch.
    assert!(!argvs[1].iter().any(|a| a.contains("discont_start")));
    r.remux.stop(&s.session_id, "test");
    r.start("77", "plex:other").unwrap();
    r.launched(3).await;
    assert_eq!(probes(&r.fake.argvs()[2]), "10M");
}

#[tokio::test]
async fn a_stalled_feed_is_remembered_as_pausing() {
    let fake = Fake::new(&format!(
        "{OUTPUT}echo \"Opening 'seg_00000.ts' for writing\" >&2\n{LIVE}"
    ));
    let r = remux_with(fake, &[], Timings::default());
    let s = r.start("79", "plex:test").unwrap();
    r.launched(1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(r.remux.full_start("79"), Some(0.0));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(13)).await;
    tokio::time::resume();
    until("the stall ends the session", || {
        !r.remux.is_active(&s.session_id)
    })
    .await;
    assert_eq!(r.remux.full_start("79"), Some(delivery::DEEP_START_SECONDS));
}

/// A dead channel's placeholder is often a short clip without sound. When it
/// has ended by the time its missing track is read, it is not redialed.
#[tokio::test]
async fn a_silent_clip_that_ends_by_itself_is_not_probed_again() {
    // The process is gone before its last lines arrive.
    let clip = "( sleep 0.3\necho \"Input #0, mpegts, from 'x':\"\n\
         echo '  Stream #0:0[0x100]: Video: h264 (High), yuv420p, 768x432, 30 fps'\n\
         echo 'Stream mapping:' ) >&2 &\nexit 0\n";
    let r = remux_with(Fake::new(clip), &[], proven());
    r.fake.again(LIVE);
    r.remux.earn("78");
    let s = r.start("78", "plex:test").unwrap();
    until("the clip has ended", || !r.remux.is_active(&s.session_id)).await;
    assert!(
        r.remux.0.patient.lock().unwrap().contains_key("78"),
        "its last lines were read"
    );
    assert_eq!(r.fake.pids().len(), 1);
}

/// The lines as FFmpeg 5.1.9 prints them (libavformat/dump.c, and
/// transcode_init in fftools/ffmpeg.c).
const LOG_5_1: &[&str] = &[
    "Input #0, mpegts, from 'http://x/1.ts':",
    "  Stream #0:0[0x100]: Video: h264 (High) ([27][0][0][0] / 0x001B), yuv420p, 1280x720, 30 fps",
    "  Stream #0:1[0x101](eng): Audio: aac (LC) ([15][0][0][0] / 0x000F), 48000 Hz, stereo, fltp",
    "Stream mapping:",
    "  Stream #0:0 -> #0:0 (copy)",
    "  Stream #0:1 -> #0:1 (aac (native) -> aac (native))",
    "Output #0, hls, to 'index.m3u8':",
    "  Stream #0:0: Video: h264 (High) ([27][0][0][0] / 0x001B), yuv420p, 1280x720",
    "  Stream #0:1(eng): Audio: aac (LC), 48000 Hz, stereo, fltp, 160 kb/s",
    "[hls @ 0x5581] Opening 'seg_00000.ts' for writing",
];

#[test]
fn the_probe_knows_the_sound_ffmpeg_plays_or_says_it_does_not_know() {
    let plays = |lines: &[String]| {
        let mut p = Probe::new(false, true, Duration::from_secs(10));
        lines.iter().fold(None, |known, line| {
            let v = p.line(line.trim(), Instant::now());
            let opened = v == Verdict::Log { arm_stall: true };
            known.or(p.plays(opened))
        })
    };
    let log = |change: &dyn Fn(&str) -> String| -> Vec<String> {
        LOG_5_1.iter().map(|l| change(l)).collect()
    };
    assert_eq!(plays(&log(&|l| l.into())), Some(Some(0x101)));
    // Sound that could not be described is announced and then not mapped.
    let mut silent = log(&|l| l.into());
    silent.remove(5);
    assert_eq!(plays(&silent), Some(None));
    // A copy alone opens its output before the mapping is printed.
    let early = silent.pop().unwrap();
    silent.insert(3, early.clone());
    assert_eq!(plays(&silent), None);
    silent.push(early);
    assert_eq!(plays(&silent), Some(None));
    // Any line in another shape: not known, rather than no sound.
    for (from, to) in [
        ("Stream mapping:", "Mapping of streams:"),
        (" -> ", " => "),
        ("[0x101]", ""),
        ("[0x101]", "[pid 257]"),
        ("[0x100]", ""),
        ("Stream #", "stream "),
    ] {
        assert_eq!(
            plays(&log(&|l| l.replace(from, to))),
            None,
            "{from:?} {to:?}"
        );
    }
}

#[test]
fn the_probe_reads_only_the_input_codec_of_a_copy_session() {
    let now = Instant::now();
    let hevc = "  Stream #0:0[0x100]: Video: hevc (Main), yuv420p";
    let mut p = Probe::new(false, true, Duration::from_secs(10));
    assert_eq!(
        p.line("Output #0, hls, to 'x':", now),
        Verdict::Log { arm_stall: false }
    );
    assert_eq!(p.line(hevc, now), Verdict::Log { arm_stall: false });
    let mut p = Probe::new(true, true, Duration::from_secs(10));
    assert_eq!(p.line(hevc, now), Verdict::Log { arm_stall: false });
    let mut p = Probe::new(false, true, Duration::from_secs(10));
    assert_eq!(p.line(hevc, now), Verdict::Reencode("hevc".into()));
    let mut p = Probe::new(false, true, Duration::from_secs(10));
    assert_eq!(
        p.line("Stream #0:0: Video: AVC", now),
        Verdict::Log { arm_stall: false }
    );
    assert_eq!(
        p.line(hevc, now),
        Verdict::Log { arm_stall: false },
        "decided once"
    );
    assert_eq!(
        p.line("[hls @ 0x1] Opening '/tmp/a/seg_00012.ts' for writing", now),
        Verdict::Log { arm_stall: true }
    );
}

#[test]
fn the_probe_counts_h264_parser_complaints_only_on_a_running_copy_of_h264() {
    let now = Instant::now();
    let w = Duration::from_secs(10);
    let h264 = "  Stream #0:0[0x100]: Video: h264 (High), yuv420p";
    let complaint = "[NULL @ 0x55d0] sps_id 9 out of range";
    let storm = |p: &mut Probe, at: Instant| {
        (0..TS_STORM_LINES)
            .map(|_| p.line(complaint, at))
            .any(|v| matches!(v, Verdict::WatchOutput(_)))
    };
    // The input probe's decoder joining mid-GOP, before any output.
    let mut p = Probe::new(false, true, w);
    p.line(h264, now);
    assert!(!p.copies_h264() || !storm(&mut p, now));
    p.line("Output #0, hls, to 'x':", now);
    assert!(p.copies_h264());
    // Spread wider than the window, the count restarts instead of tripping.
    for i in 0..TS_STORM_LINES * 2 {
        let at = now + (w + Duration::from_millis(1)) * i;
        assert_eq!(p.line(complaint, at), Verdict::Log { arm_stall: false });
    }
    assert!(storm(&mut p, now + w * 100));
    // A re-encode, and a channel with no video line, promise no H.264 copy.
    let mut p = Probe::new(true, true, w);
    p.line(h264, now);
    p.line("Output #0, hls, to 'x':", now);
    assert!(!p.copies_h264() && !storm(&mut p, now));
    let mut p = Probe::new(false, true, w);
    p.line("Output #0, hls, to 'x':", now);
    assert!(!p.copies_h264() && !storm(&mut p, now));
}

#[test]
fn the_probe_tells_a_refusal_from_silence_and_from_unreadable_bytes() {
    let after = |lines: &[&str]| {
        let mut p = Probe::new(false, true, Duration::from_secs(10));
        for l in lines {
            p.line(l, Instant::now());
        }
        (p.provider_sent(), p.http_status)
    };
    let sps = "[h264 @ 0x55e3706a3780] non-existing SPS 0 referenced in buffering period";
    let opened = "Input #0, mpegts, from 'https://x/1.ts':";
    assert_eq!(after(&[]), ("nothing", None));
    assert_eq!(
        after(&["Error opening input: Connection refused"]),
        ("nothing", None)
    );
    // The 2026-12-17 21:23Z restarts: these lines, then 16 s of nothing.
    assert_eq!(after(&[sps, sps]), ("unreadable", None));
    // Joining mid-picture complains first on a healthy feed too.
    assert_eq!(after(&[sps, opened]), ("video", None));
    for (text, code) in [("503 Service Unavailable", 503), ("403 Forbidden", 403)] {
        assert_eq!(
            after(&[&format!("[https @ 0x810c1c000] HTTP error {text}")]),
            ("refused", Some(code))
        );
    }
}

/// A launch that never opens the provider's stream still says why.
#[tokio::test]
async fn a_refused_launch_keeps_the_providers_status() {
    let temp = tempfile::tempdir().unwrap();
    let pool = crate::db::open(temp.path().join("iptv.db").to_str().unwrap())
        .await
        .unwrap();
    let r = remux_with(
        Fake::new("echo '[https @ 0x1] HTTP error 429 Too Many Requests' >&2\nexit 1\n"),
        &[],
        Timings::default(),
    );
    r.remux.keep_history(&pool);
    r.start("10", "plex:test").unwrap();
    let saved: (String, String, Option<i64>) =
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let row =
                    sqlx::query_as("SELECT outcome,provider_sent,http_status FROM remux_runs")
                        .fetch_optional(&pool)
                        .await
                        .unwrap();
                if let Some(row) = row {
                    return row;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    assert_eq!(saved, ("error".into(), "refused".into(), Some(429)));
}

#[tokio::test]
async fn heartbeat_extends_and_stop_removes() {
    let r = r(LIVE);
    let s = r.start("10", "plex:test").unwrap();
    let before = r.remux.list()[0].last_seen;
    tokio::time::sleep(Duration::from_millis(5)).await;
    r.remux.heartbeat(&s.session_id);
    assert!(r.remux.list()[0].last_seen > before);
    r.remux.stop(&s.session_id, "manual");
    assert!(r.ids().is_empty());
}

#[tokio::test]
async fn an_exit_removes_the_session_and_its_dir() {
    let r = r("exit 3\n");
    let s = r.start("11", "plex:test").unwrap();
    r.gone(&s.session_id).await;
    until("dir removed", || !s.dir.exists()).await;
}

#[tokio::test]
async fn a_feed_is_tagged_dead_on_the_second_fast_clean_eof_not_the_first() {
    let r = r("exit 0\n");
    let a = r.start("70", "plex:test").unwrap();
    r.gone(&a.session_id).await;
    assert!(
        !r.dead.is_dead("70"),
        "one fast clean EOF may be a provider kick"
    );
    let b = r.start("70", "plex:test").unwrap();
    r.gone(&b.session_id).await;
    until("tagged dead", || r.dead.is_dead("70")).await;
}

#[tokio::test]
async fn corrupt_exits_and_our_own_kills_are_not_dead_feeds() {
    for (script, id) in [("exit 255\n", "71"), ("kill -KILL $$\n", "72")] {
        let r = r(script);
        for _ in 0..2 {
            let s = r.start(id, "plex:test").unwrap();
            r.gone(&s.session_id).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!r.dead.is_dead(id), "{script}");
    }
}

#[tokio::test]
async fn a_graceful_exit_0_from_our_own_sigterm_is_never_a_strike() {
    let r = r(LIVE);
    for i in 1..=2 {
        let s = r.start("75", "plex:test").unwrap();
        r.armed(i).await;
        let terms = r.fake.terms();
        r.remux.stop(&s.session_id, "forget");
        until("exited", || {
            r.fake.terms() > terms && r.remux.draining_count() == 0
        })
        .await;
    }
    assert!(!r.dead.is_dead("75"));
}

#[tokio::test]
async fn a_clean_exit_after_a_long_healthy_run_is_not_a_dead_feed() {
    let t = Timings {
        dead_lifetime: Duration::ZERO,
        ..Timings::default()
    };
    let r = remux_with(Fake::new("exit 0\n"), &[], t);
    for _ in 0..2 {
        let s = r.start("73", "plex:test").unwrap();
        r.gone(&s.session_id).await;
    }
    assert!(!r.dead.is_dead("73"));
}

#[tokio::test(start_paused = true)]
async fn every_sibling_of_an_all_dead_channel_is_remembered_across_a_four_feed_walk() {
    // Each feed plays a ~30 s slate then EOFs cleanly; two passes (strike,
    // then tag) take ~240 s. When the last one is tagged, the first must
    // still be remembered or the offline answer never fires.
    let dead = DeadFeeds::default();
    let siblings = ["201", "202", "203", "204"];
    for _ in 0..2 {
        for sid in siblings {
            tokio::time::advance(Duration::from_secs(30)).await;
            dead.strike(sid);
        }
    }
    for sid in siblings {
        assert!(dead.is_dead(sid), "{sid}");
    }
}

#[tokio::test]
async fn drain_waits_for_every_child_to_exit_after_releasing_its_entry() {
    let r = r(SLOW_TERM);
    r.start("20", "plex:a").unwrap();
    r.start("21", "plex:b").unwrap();
    r.armed(1).await;
    r.armed(2).await;
    let t0 = Instant::now();
    r.remux.drain(Duration::from_secs(2)).await;
    assert!(r.ids().is_empty());
    assert_eq!(r.remux.draining_count(), 0);
    assert!(
        t0.elapsed() >= Duration::from_millis(250),
        "returned before the children exited"
    );
}

#[tokio::test]
async fn drain_also_waits_for_children_stopped_before_it_began() {
    let r = r(SLOW_TERM);
    let s = r.start("23", "plex:a").unwrap();
    r.armed(1).await;
    r.remux.stop(&s.session_id, "manual");
    assert_eq!(r.remux.draining_count(), 1);
    r.remux.drain(Duration::from_secs(2)).await;
    assert_eq!(r.remux.draining_count(), 0);
}

#[tokio::test]
async fn drain_is_a_no_op_with_no_sessions() {
    let r = r(LIVE);
    let t0 = Instant::now();
    r.remux.drain(Duration::from_secs(2)).await;
    assert!(t0.elapsed() < Duration::from_millis(100));
}

#[tokio::test]
async fn at_capacity_a_new_viewer_is_refused_and_buffered_streams_are_kept() {
    let r = remux_with(
        Fake::new(LIVE),
        &[("IPTV_MAX_UPSTREAM_CONNECTIONS", "2")],
        Timings::default(),
    );
    let a = r.start("24", "plex:a").unwrap();
    let b = r.start("25", "plex:b").unwrap();
    r.launched(2).await;
    // Silent 80 s: a buffered player, not an abandoned one.
    r.remux.backdate(&a.session_id, Duration::from_secs(80));
    assert!(r.start("26", "plex:c").is_none());
    let mut ids = r.ids();
    ids.sort();
    let mut want = vec![a.session_id, b.session_id];
    want.sort();
    assert_eq!(ids, want);
    assert_eq!(r.remux.draining_count(), 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(r.fake.argvs().len(), 2);
    assert_eq!(r.fake.terms(), 0);
}

#[tokio::test]
async fn a_dvr_reservation_plus_a_draining_remux_leave_no_slot() {
    let r = remux_with(
        Fake::new(SLOW_TERM),
        &[("IPTV_MAX_UPSTREAM_CONNECTIONS", "2")],
        Timings::default(),
    );
    r.tracker
        .try_acquire(Acquire {
            sub: "dvr:1".into(),
            session_id: "recording".into(),
            kind: Kind::Live,
            resource_id: "27".into(),
            ip: None,
            title: None,
            kind_cap: None,
            replace_live: false,
        })
        .unwrap();
    let old = r.start("28", "plex:a").unwrap();
    r.armed(1).await;
    r.remux.stop(&old.session_id, "manual");
    assert!(r.start("29", "plex:a").is_none());
    assert_eq!(r.fake.argvs().len(), 1);
    until("the old child exited", || r.remux.draining_count() == 0).await;
    assert!(r.start("29", "plex:a").is_some());
}

#[tokio::test]
async fn at_capacity_only_an_idle_session_is_reclaimed_and_the_dial_waits_for_its_exit() {
    let r = remux_with(
        Fake::new(SLOW_TERM),
        &[("IPTV_MAX_UPSTREAM_CONNECTIONS", "2")],
        Timings::default(),
    );
    let a = r.start("40", "plex:a").unwrap();
    let b = r.start("41", "plex:b").unwrap();
    r.launched(2).await;
    r.remux.backdate(&a.session_id, Duration::from_secs(95));
    // Evicts a, but a still holds its socket: deferred, never cap+1.
    assert!(r.start("42", "plex:c").is_none());
    assert!(!r.remux.is_active(&a.session_id));
    assert_eq!(r.remux.draining_count(), 1);
    assert_eq!(r.remux.live_upstream_count(), 2);
    assert_eq!(r.fake.argvs().len(), 2);
    // A retry while a drains evicts nothing more.
    assert!(r.start("42", "plex:c").is_none());
    assert!(r.remux.is_active(&b.session_id));
    until("a exited", || r.remux.draining_count() == 0).await;
    let c = r.start("42", "plex:c").unwrap();
    r.launched(3).await;
    let ids = r.ids();
    assert!(ids.contains(&b.session_id) && ids.contains(&c.session_id));
    assert_eq!(r.remux.live_upstream_count(), 2);
}

#[tokio::test]
async fn the_idle_reap_stops_a_session_nobody_polls() {
    let t = Timings {
        sweep_every: Duration::from_millis(50),
        ..Timings::default()
    };
    let r = remux_with(Fake::new(LIVE), &[], t);
    let s = r.start("12", "plex:a").unwrap();
    r.armed(1).await;
    r.remux.backdate(&s.session_id, Duration::from_secs(80));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        r.remux.is_active(&s.session_id),
        "80 s of buffered silence is kept"
    );
    r.remux.backdate(&s.session_id, Duration::from_secs(11));
    r.gone(&s.session_id).await;
    until("SIGTERM", || r.fake.terms() == 1).await;
}

#[tokio::test]
async fn a_failed_spawn_registers_nothing_and_cleans_up() {
    let fake = Fake::new(LIVE);
    let mut pairs = fake.pairs();
    pairs[0].1 = fake.dir.path().join("missing-ffmpeg").display().to_string();
    let all: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let config = test_config(&all);
    let tracker = Arc::new(Tracker::new(10, 30_000));
    let remux = Remux::new(&config, tracker, Arc::default(), Egress::start(""));
    let s = remux
        .start("31", "plex:test", "https://x/y.ts", false)
        .unwrap()
        .unwrap();
    assert!(!remux.is_active(&s.session_id));
    assert!(!s.dir.exists());
}

#[tokio::test]
async fn non_http_and_malformed_upstreams_are_refused_before_any_spawn() {
    let r = r(LIVE);
    let e = r
        .remux
        .start("32", "p", "file:///etc/passwd", false)
        .unwrap_err();
    assert!(e.contains("protocol not allowed"), "{e}");
    let e = r.remux.start("33", "p", "not a url", false).unwrap_err();
    assert!(e.contains("not a valid URL"), "{e}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(r.fake.pids().is_empty());
    assert!(r.ids().is_empty());
}

#[test]
fn scrub_redacts_path_and_query_creds_and_leaves_clean_lines() {
    let s = |l: &str| scrub(l, "testuser", "secret123");
    let out = s("https://iptv.example.com/live/testuser/secret123/1234.ts: Connection refused");
    assert!(!out.contains("secret123") && !out.contains("testuser"));
    assert!(out.contains("REDACTED") && out.contains("iptv.example.com"));
    assert!(out.contains("1234.ts") && out.contains("Connection refused"));

    let out = s(
        "GET https://iptv.example.com/player_api.php?username=testuser&password=secret123&action=get_live_streams failed",
    );
    assert!(!out.contains("secret123") && !out.contains("testuser"));
    assert!(out.contains("username=REDACTED") && out.contains("password=REDACTED"));
    assert!(out.contains("action=get_live_streams"));

    let clean = "[rtsp @ 0x7f] Retrying with TCP";
    assert_eq!(s(clean), clean);

    let out = s("https://other.host.com/live/someuser/somepass/99.ts: Timeout");
    assert!(out.contains("/REDACTED/REDACTED/"));
    assert!(!out.contains("someuser") && !out.contains("somepass"));

    // The percent-encoded form ffmpeg echoes for reserved characters.
    let out = scrub("http://h/x?a=p%40ss%2Fw", "u", "p@ss/w");
    assert!(!out.contains("p%40ss%2Fw"), "{out}");
}

// ── Feed-check captures (aux upstream slots) ─────────────────────────────────

/// A capture (its argv asks for rawvideo) runs until `$c/release` exists, then
/// exits 0; anything else is a LIVE remux.
const CAPTURE: &str = "case \"$*\" in *rawvideo*) while [ ! -f \"$c/release\" ]; do sleep 0.05; done; exit 0;; esac\n";

fn capped() -> R {
    remux_with(
        Fake::new(&format!("{CAPTURE}{LIVE}")),
        &[("IPTV_MAX_UPSTREAM_CONNECTIONS", "2")],
        Timings::default(),
    )
}

fn capture_args(url: &str) -> Vec<String> {
    let proxy = ["-http_proxy", "http://127.0.0.1:1"].map(String::from);
    crate::fingerprint::live_capture_args(url, 1, "ua", &proxy)
}

#[tokio::test]
async fn completed_workers_leave_an_anonymous_summary_across_restarts() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("iptv.db");
    let pool = crate::db::open(path.to_str().unwrap()).await.unwrap();
    // The segment arms the 200 ms stall watchdog, and the storm must be read
    // before it fires to count as a clock warning. One write smaller than
    // PIPE_BUF reaches the supervisor whole, so the watchdog cannot fire
    // while a slow shell is still printing the storm line by line.
    let fake = Fake::new(&format!("cat \"$c/stderr\" >&2\n{LIVE}"));
    let mut stderr =
        "Output #0, hls, to 'index.m3u8':\nOpening 'seg_00000.ts' for writing\n".to_string();
    for _ in 0..TS_STORM_LINES {
        stderr += STORM_LINE;
        stderr.push('\n');
    }
    assert!(stderr.len() < 4096, "more than one atomic pipe write");
    std::fs::write(fake.ctl().join("stderr"), stderr).unwrap();
    fake.again(LIVE);
    let r = remux_with(fake, &[], proven());
    r.remux.keep_history(&pool);
    let s = r.start("13579", "plex:private-profile").unwrap();
    r.launched(2).await;
    r.remux.stop(&s.session_id, "test");
    tokio::time::timeout(Duration::from_secs(5), async {
        while sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM remux_runs")
            .fetch_one(&pool)
            .await
            .unwrap()
            < 2
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    pool.close().await;
    let pool = crate::db::open(path.to_str().unwrap()).await.unwrap();
    let saved: Vec<(String, i64, bool, bool, bool, bool)> = sqlx::query_as(
        "SELECT outcome,segments,first_segment_ms IS NOT NULL,clock_warning,resumed,retry_spawned \
         FROM remux_runs ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        saved,
        [
            ("stall".into(), 1, true, true, false, true),
            ("stop".into(), 0, false, false, true, false)
        ]
    );
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('remux_runs') ORDER BY cid")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        columns,
        [
            "id",
            "ended_ms",
            "lived_ms",
            "first_segment_ms",
            "segments",
            "clock_warning",
            "static_picture",
            "resumed",
            "retry_spawned",
            "outcome",
            "provider_sent",
            "http_status",
            "first_listed_ms"
        ]
    );
}

#[tokio::test]
async fn cancelling_an_idle_comparison_reaps_its_decoder_and_leaves_playback_alone() {
    let r = capped();
    let session = r.start("40", "plex:a").unwrap();
    let c = r.remux.capture_aux(capture_args("https://x/b.ts")).unwrap();
    let kill = c.kill.clone();
    let mut waiting = Box::pin(c.frames());
    tokio::select! {
        biased;
        _ = &mut waiting => panic!("unexpected capture exit"),
        _ = r.launched(2) => {}
    }
    drop(waiting);
    assert!(kill.is_cancelled());
    until("idle worker to yield its slot", || {
        r.remux.live_upstream_count() == 1
    })
    .await;
    assert!(r.remux.is_active(&session.session_id));
    r.remux.stop(&session.session_id, "test");
}

#[tokio::test]
async fn a_running_optional_decoder_yields_to_memory_pressure() {
    let child = tokio::process::Command::new("sleep")
        .arg("10")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let viewer = CancellationToken::new();
    let released = read_frames(child, viewer.clone(), std::future::ready(()));
    let capture = tokio::time::timeout(Duration::from_secs(3), released)
        .await
        .expect("decoder reaped");
    assert!(capture.killed && !capture.ok && capture.frames.is_empty());
    assert!(!viewer.is_cancelled());
}

#[tokio::test]
async fn a_proven_freeze_reopens_only_the_same_source_once_in_the_same_session() {
    // Each local probe reads a different closed window. The first shows
    // healthy A/V, the next two a repeated picture with no audio packets.
    let script = r#"
case "$*" in
  *framecrc*)
    case "$*" in
      *seg_00000.ts*) cp "$c/window5" index.m3u8; cat "$c/live"; cat "$c/av" >&2;;
      *seg_00005.ts*) cp "$c/window10" index.m3u8; cat "$c/still"; cat "$c/video" >&2;;
      *seg_00010.ts*) cp "$c/window15" index.m3u8; cat "$c/still"; cat "$c/video" >&2;;
      *) exit 1;;
    esac
    exit 0;;
esac
if [ ! -f index.m3u8 ]; then cp "$c/window0" index.m3u8; fi
"#;
    let fake = Fake::new(&format!("{script}{OUTPUT}exec sleep 12\n"));
    let ctl = fake.ctl();
    for start in [0, 5, 10, 15] {
        let window = (start..start + 5)
            .map(|i| format!("#EXTINF:2.000,\nseg_{i:05}.ts\n"))
            .collect::<String>();
        std::fs::write(ctl.join(format!("window{start}")), window).unwrap();
    }
    for (file, live) in [("live", true), ("still", false)] {
        let bytes = (0..5)
            .flat_map(|i| {
                (0..64 * 36).map(move |j| {
                    if j % 2 == 0 {
                        220u8
                    } else if live {
                        20 + i * 20
                    } else {
                        20
                    }
                })
            })
            .collect::<Vec<_>>();
        std::fs::write(ctl.join(file), bytes).unwrap();
    }
    let video = "#tb 0: 1/1\n0,0,0,1,2304,0x0\n0,2,2,1,2304,0x0\n0,4,4,1,2304,0x0\n0,6,6,1,2304,0x0\n0,8,8,1,2304,0x0\n";
    std::fs::write(ctl.join("video"), video).unwrap();
    std::fs::write(
        ctl.join("av"),
        format!("{video}#tb 1: 1/1\n1,0,0,1,64,0x0\n1,8,8,1,64,0x0\n"),
    )
    .unwrap();
    let r = remux_with(
        fake,
        &[("IPTV_MAX_UPSTREAM_CONNECTIONS", "1")],
        Timings {
            picture_interval: Duration::from_millis(60),
            ..Timings::default()
        },
    );
    let s = r.start("78", "plex:a").unwrap();
    r.launched(5).await;
    let calls = r.fake.argvs();
    assert_eq!(calls.len(), 5, "only one repair permitted per session");
    assert!(
        calls[1..4]
            .iter()
            .all(|args| flag(args, "-protocol_whitelist") == "file,concat"
                && flag(args, "-i").starts_with("concat:")
                && !flag(args, "-i").contains("://"))
    );
    assert_eq!(flag(&calls[0], "-i"), flag(&calls[4], "-i"));
    assert!(flag(&calls[4], "-hls_flags").contains("discont_start"));
    assert_eq!(r.ids(), std::slice::from_ref(&s.session_id));
    assert_eq!(r.remux.live_upstream_count(), 1);
    assert!(!r.remux.is_dead("78"));
    r.remux.stop(&s.session_id, "test");
    r.gone(&s.session_id).await;
}

#[tokio::test]
async fn a_capture_takes_only_a_free_slot_and_counts_against_the_cap_until_it_exits() {
    let r = capped();
    r.start("40", "plex:a").unwrap();
    let capture = r.remux.capture_aux(capture_args("https://x/b.ts")).unwrap();
    assert_eq!(r.remux.live_upstream_count(), 2);
    assert!(
        r.remux
            .capture_aux(capture_args("https://x/c.ts"))
            .is_none()
    );
    std::fs::write(r.fake.ctl().join("release"), "").unwrap();
    let c = capture.frames().await;
    assert!(c.ok && !c.killed);
    assert_eq!(r.remux.live_upstream_count(), 1);
}

/// The slice's preemption proof: a viewer's remux start at the cap kills the
/// in-flight capture, which stays counted until its process exits.
#[tokio::test]
async fn a_remux_start_preempts_an_in_flight_capture() {
    let r = capped();
    r.start("41", "plex:a").unwrap();
    let capture = r.remux.capture_aux(capture_args("https://x/b.ts")).unwrap();
    r.launched(2).await;
    // The viewer's dial at the cap kills the capture and defers one poll.
    assert!(r.start("42", "plex:b").is_none());
    assert!(capture.kill.is_cancelled());
    assert_eq!(r.remux.live_upstream_count(), 2);
    let c = capture.frames().await;
    assert!(c.killed && !c.ok);
    assert_eq!(r.remux.live_upstream_count(), 1);
    assert!(r.start("42", "plex:b").is_some());
}

#[tokio::test]
async fn a_viewer_about_to_dial_yields_waiting_for_the_killed_capture_to_exit() {
    let r = capped();
    r.start("43", "plex:a").unwrap();
    let capture = r.remux.capture_aux(capture_args("https://x/b.ts")).unwrap();
    r.remux.yield_aux("test", Duration::from_secs(3)).await;
    assert!(capture.kill.is_cancelled());
    assert_eq!(r.remux.live_upstream_count(), 1);
    assert!(capture.frames().await.killed);
}

#[tokio::test]
async fn yield_leaves_a_capture_alone_when_the_cap_has_room() {
    let r = capped();
    let capture = r.remux.capture_aux(capture_args("https://x/b.ts")).unwrap();
    r.remux.yield_aux("test", Duration::from_secs(3)).await;
    assert!(!capture.kill.is_cancelled());
    std::fs::write(r.fake.ctl().join("release"), "").unwrap();
    assert!(capture.frames().await.ok);
}

#[cfg(feature = "requires-ffmpeg")]
mod real_ffmpeg {
    //! Run the real ffmpeg on PATH through the egress proxy to a local provider.
    use super::*;
    use crate::streams::{MANIFEST_WAIT, START_SEGMENTS};
    use futures_util::StreamExt;

    // The five-second shell-stub deadline assumes instant encoding. Check
    // the real player's startup budget, then allow real-time processing of
    // the additional two-second segments used to examine splices.
    async fn published(remux: &Remux, s: &Started, target: usize) -> String {
        let start = Instant::now();
        let extra = target.saturating_sub(START_SEGMENTS) as u64;
        let limit = MANIFEST_WAIT + Duration::from_secs(2 * extra);
        loop {
            let text = std::fs::read_to_string(&s.manifest_path).unwrap_or_default();
            let count = text.lines().filter(|l| l.ends_with(".ts")).count();
            let age = start.elapsed();
            assert!(
                remux.is_active(&s.session_id),
                "worker exited with {count} segments"
            );
            assert!(
                count >= START_SEGMENTS || age < MANIFEST_WAIT,
                "only {count} segments at startup"
            );
            assert!(age < limit, "only {count}/{target} segments after {age:?}");
            if count >= target {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_real_ffmpeg_remux_writes_a_playable_starting_window() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.ts");
        let made = tokio::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=25",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440",
                "-t",
                "12",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-threads",
                "1",
                "-g",
                "25",
                "-c:a",
                "aac",
                "-f",
                "mpegts",
            ])
            .arg(&src)
            .status()
            .await
            .expect("ffmpeg on PATH");
        assert!(made.success());
        let bytes = std::fs::read(&src).unwrap();
        let (remux, s) = play(dir.path(), bytes).await;
        let text = published(&remux, &s, START_SEGMENTS).await;
        assert!(crate::remux_map::manifest_ready(
            &s.manifest_path,
            START_SEGMENTS
        ));
        assert!(text.contains("#EXT-X-MEDIA-SEQUENCE:0"), "{text}");
        assert!(s.dir.join("seg_00000.ts").metadata().unwrap().len() > 0);
        assert!(
            !remux.needs_reencode("1"),
            "h264 input stays on the copy path"
        );
        remux.stop(&s.session_id, "test");
    }

    /// Audio that starts five seconds in is announced from the first packet,
    /// but the short probe cannot describe it. It must still be played.
    #[tokio::test]
    async fn a_real_late_audio_track_is_in_the_published_segments() {
        let dir = tempfile::tempdir().unwrap();
        let out = tokio::process::Command::new("ffmpeg")
            .args("-v error -f lavfi -i testsrc2=size=160x90:rate=30 -itsoffset 5 -f lavfi -i sine=frequency=440 -map 0:v -map 1:a -t 30 -c:v libx264 -preset ultrafast -threads 1 -g 30 -c:a aac -max_interleave_delta 0 -f mpegts pipe:1".split(' '))
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
        let (remux, s) = play_as(dir.path(), out.stdout, false, true).await;
        published(&remux, &s, 8).await;
        assert!(remux.0.patient.lock().unwrap().contains_key("1"));
        let seg = tokio::process::Command::new("ffprobe")
            .args("-v error -show_entries stream=codec_type -of csv=p=0".split(' '))
            .arg(s.dir.join("seg_00007.ts"))
            .output()
            .await
            .unwrap();
        let kinds = String::from_utf8(seg.stdout).unwrap();
        assert!(
            kinds.contains("audio") && kinds.contains("video"),
            "{kinds}"
        );
        remux.stop(&s.session_id, "test");
    }

    /// A relaunch joins between keyframes, where the short probe finds no
    /// picture size. The encoder must start from the first one it can decode.
    #[tokio::test]
    async fn a_real_reencode_starts_from_a_feed_joined_between_keyframes() {
        let dir = tempfile::tempdir().unwrap();
        let out = tokio::process::Command::new("ffmpeg")
            .args("-v error -f lavfi -i testsrc2=size=160x90:rate=30 -f lavfi -i sine=frequency=440 -t 30 -c:v libx264 -preset ultrafast -threads 1 -g 90 -c:a aac -f mpegts pipe:1".split(' '))
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
        // From a tenth of the way in: whole packets, no keyframe for a while.
        let from = out.stdout.len() / 188 / 10 * 188;
        let (remux, s) = play_as(dir.path(), out.stdout[from..].to_vec(), true, true).await;
        published(&remux, &s, 4).await;
        assert!(!remux.0.patient.lock().unwrap().contains_key("1"));
        remux.stop(&s.session_id, "test");
    }

    async fn play(dir: &Path, bytes: Vec<u8>) -> (Remux, Started) {
        play_as(dir, bytes, false, false).await
    }

    async fn play_as(dir: &Path, bytes: Vec<u8>, reencode: bool, early: bool) -> (Remux, Started) {
        play_each(dir, vec![bytes], reencode, early).await
    }

    /// Connection `n` is sent `bodies[n]`; later ones repeat the last body.
    async fn play_each(
        dir: &Path,
        bodies: Vec<Vec<u8>>,
        reencode: bool,
        early: bool,
    ) -> (Remux, Started) {
        let (remux, s, _) = play_over(dir, bodies, reencode, early, 3000).await;
        (remux, s)
    }

    /// As `play_each`, over `ms`; also the count of connections.
    async fn play_over(
        dir: &Path,
        bodies: Vec<Vec<u8>>,
        reencode: bool,
        early: bool,
        ms: u64,
    ) -> (Remux, Started, Arc<std::sync::atomic::AtomicUsize>) {
        // Pace the file, then hold the connection open. An EOF would tear
        // down the session and remove its segments mid-inspection.
        let dials = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = dials.clone();
        let app = axum::Router::new().fallback(move || {
            let n = count.fetch_add(1, Ordering::SeqCst);
            let bytes = bodies[n.min(bodies.len() - 1)].clone();
            async move {
                let chunks: Vec<Vec<u8>> = bytes.chunks(64 * 1024).map(<[u8]>::to_vec).collect();
                let pace = Duration::from_millis(ms / chunks.len().max(1) as u64);
                // A busy runner can wake a timer late. Anchor every chunk
                // to the start so scheduling delays do not accumulate and
                // turn a 3 s fixture into a 5 s playback test timeout.
                let start = Instant::now();
                let feed = futures_util::stream::unfold(
                    chunks.into_iter().enumerate(),
                    move |mut it| async move {
                        let (i, c) = it.next()?;
                        sleep_until(start + pace * (i as u32 + 1)).await;
                        Some((Ok::<_, std::io::Error>(c), it))
                    },
                );
                axum::body::Body::from_stream(feed.chain(futures_util::stream::pending()))
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let tmp = dir.join("tmp");
        let config = test_config(&[
            ("XTREAM_HOST", provider.as_str()),
            ("XTREAM_USERNAME", "u"),
            ("XTREAM_PASSWORD", "p"),
            ("IPTV_EARLY_START", "1"),
            ("IPTV_REMUX_TMP_DIR", tmp.to_str().unwrap()),
        ]);
        let remux = Remux::new(
            &config,
            Arc::new(Tracker::new(4, 30_000)),
            Arc::default(),
            Egress::start(&provider),
        );
        if early {
            remux.earn("1");
        }
        let s = remux
            .start(
                "1",
                "plex:real",
                &format!("{provider}/live/u/p/1.ts"),
                reencode,
            )
            .unwrap()
            .unwrap();
        (remux, s, dials)
    }

    /// `secs` of a clip that goes white and beeps for the first second of every
    /// four, so a decoder can tell what belongs together. The clocks start at
    /// `from`. No sound at all when `audio` is empty.
    async fn flash(from: u32, secs: u32, audio: &str) -> Vec<u8> {
        let gate = format!("lt(mod(t+{from},4),1)");
        let mut c = tokio::process::Command::new("ffmpeg");
        c.args(["-v", "error", "-f", "lavfi", "-i"]).arg(format!(
            "color=black:s=160x90:r=30,drawbox=c=white:t=fill:enable='{gate}'"
        ));
        if !audio.is_empty() {
            c.args(["-f", "lavfi", "-i"])
                .arg(format!("aevalsrc='sin(2764*t)*{gate}':s=48000"))
                .args(audio.split(' '));
        }
        let offset = (from + 1).to_string();
        let out = c
            .args(["-t", &secs.to_string(), "-c:v", "libx264", "-preset"])
            .args(["ultrafast", "-threads", "1", "-g", "60", "-sc_threshold"])
            .args(["0", "-output_ts_offset", &offset, "-muxdelay", "0"])
            // Padded, so that pacing by bytes is pacing by time.
            .args(["-muxrate", "600k", "-f", "mpegts", "pipe:1"])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    /// Drop the sound packets sent in part of the feed (fractions of it).
    fn without_sound(feed: &[u8], from: f64, to: f64) -> Vec<u8> {
        let share = |i: usize| (i * 188) as f64 / feed.len() as f64;
        feed.chunks_exact(188)
            .enumerate()
            .filter(|(i, p)| [p[1] & 31, p[2]] != [1, 1] || !(from..to).contains(&share(*i)))
            .flat_map(|(_, p)| p.to_vec())
            .collect()
    }

    /// When the picture turns white and when the beep starts, in the last
    /// `n` listed segments.
    async fn flashes(dir: &Path, n: usize) -> (Vec<f64>, Vec<f64>) {
        let text = std::fs::read_to_string(dir.join("index.m3u8")).unwrap();
        let names: Vec<&str> = text.lines().filter(|l| l.ends_with(".ts")).collect();
        let last = names[names.len().saturating_sub(n)..].join("|");
        let out = tokio::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-nostdin", "-i"])
            .arg(format!("concat:{last}"))
            .args(["-vf", "blackdetect=d=0.5", "-af"])
            .args(["silencedetect=n=-30dB:d=0.5", "-f", "null", "-"])
            .current_dir(dir)
            .output()
            .await
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr).into_owned();
        let find = |tag: &str| {
            log.split(tag)
                .skip(1)
                .filter_map(|r| r.split_whitespace().next()?.parse().ok())
                .collect()
        };
        (find("black_end:"), find("silence_end: "))
    }

    /// Play `secs` of a feed at three times its speed. The end of it must sound
    /// with its picture, on the one connection. Returns the playlist and the
    /// seams in it.
    async fn sounds_right(name: &str, feed: Vec<u8>, secs: f64) -> (String, usize) {
        let dir = tempfile::tempdir().unwrap();
        let ms = (secs * 1000.0 / 3.0) as u64;
        let (remux, s, dials) = play_over(dir.path(), vec![feed], false, false, ms).await;
        // All but what the muxer keeps for the segment being written.
        let limit = Duration::from_millis(ms) + Duration::from_secs(60);
        let give_up = Instant::now() + limit - Duration::from_secs(10);
        let listed = || crate::remux_map::listed_seconds(&s.manifest_path);
        until_within(limit, name, || {
            assert!(remux.is_active(&s.session_id), "{name}: session ended");
            listed() >= secs - 7.0 || Instant::now() > give_up
        })
        .await;
        let (white, beep) = flashes(&s.dir, 6).await;
        let together = |b: &f64| white.iter().any(|w| (w - b).abs() < 0.2);
        assert!(
            beep.len() >= 2 && beep.iter().all(together),
            "{name}: picture {white:?}, sound {beep:?}"
        );
        assert!(listed() >= secs - 7.0, "{name}: {} s shown", listed());
        assert_eq!(dials.load(Ordering::SeqCst), 1, "{name}: redialed");
        let text = std::fs::read_to_string(&s.manifest_path).unwrap();
        remux.stop(&s.session_id, "test");
        // The one before the first segment never reaches a player.
        let played = text.split_once(".ts").unwrap().1;
        let seams = played.matches("#EXT-X-DISCONTINUITY\n").count();
        (text, seams)
    }

    const AAC: &str = "-c:a aac";

    /// Sim finding F8, and its relatives: every kind of feed that FFmpeg's
    /// first look at the tracks gets wrong. All 60 s long.
    #[tokio::test]
    async fn sound_that_comes_late_or_changes_is_played() {
        let clip = flash(0, 60, AAC).await;
        let missing = without_sound(&clip, 0.0, 20.0 / 60.0);
        let late = [flash(0, 20, "").await, flash(20, 40, AAC).await].concat();
        let start = flash(0, 20, AAC).await;
        let (ac3, mp2) = ("-c:a ac3", "-c:a mp2");
        let to_ac3 = [start.clone(), flash(20, 40, ac3).await].concat();
        let from_mp2 = [flash(0, 20, mp2).await, flash(20, 40, AAC).await].concat();
        let moved = "-c:a aac -streamid 1:300";
        let moved = [start, flash(20, 40, moved).await].concat();
        for (name, feed) in [
            ("missing at the start", missing),
            ("announced late", late),
            ("AAC to AC-3", to_ac3),
            ("MP2 to AAC", from_mp2),
            ("another PID", moved),
        ] {
            let (text, seams) = sounds_right(name, feed, 60.0).await;
            assert_eq!(seams, 1, "{name}: {text}");
        }
    }

    /// Sim finding F10. The clip is 60 s; the sound is gone from 20 s on.
    #[tokio::test]
    async fn sound_that_drops_out_comes_back_with_its_picture() {
        let clip = flash(0, 60, AAC).await;
        let (_, seams) = sounds_right("healthy", clip.clone(), 60.0).await;
        assert_eq!(seams, 0, "a healthy feed keeps its one ffmpeg");
        for gone in [6.0, 26.0] {
            let feed = without_sound(&clip, 20.0 / 60.0, (20.0 + gone) / 60.0);
            let (text, seams) = sounds_right(&format!("{gone} s"), feed, 60.0).await;
            assert_eq!(seams, 1, "{text}");
        }
    }

    /// Eight seconds of reordered H.264 video with keyframes every two seconds.
    async fn piece(offset: &str, extra: &[&str]) -> Vec<u8> {
        let output = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=30",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
            .args([
                "-t",
                "8",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-threads",
                "1",
            ])
            .args(["-bf", "2", "-g", "60", "-sc_threshold", "0", "-c:a", "aac"])
            .args([
                "-output_ts_offset",
                offset,
                "-muxdelay",
                "0",
                "-mpegts_flags",
                "+initial_discontinuity",
            ])
            .args(extra)
            .args(["-f", "mpegts", "pipe:1"])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[tokio::test]
    async fn a_codec_switch_on_the_open_connection_is_reencoded_into_h264_that_decodes() {
        // Sim seed 69. The provider's open connection goes from H.264 to
        // MPEG-2 on the same PIDs and stays there; a new connection carries
        // MPEG-2 from its first packet. The copy session kept publishing
        // segments labelled H.264 that held MPEG-2.
        let mpeg2 = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=160x90:rate=30")
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
            .args(["-t", "30", "-c:v", "mpeg2video", "-bf", "0", "-g", "30"])
            .args(["-threads", "1", "-c:a", "aac", "-output_ts_offset", "8"])
            .args(["-muxdelay", "0", "-f", "mpegts", "pipe:1"])
            .output()
            .await
            .unwrap();
        assert!(mpeg2.status.success());
        let switched = [piece("0", &[]).await, mpeg2.stdout.clone()].concat();
        let dir = tempfile::tempdir().unwrap();
        let (remux, s) = play_each(dir.path(), vec![switched, mpeg2.stdout], false, false).await;
        // Segments published after the relaunch's discontinuity.
        let healed = |text: &str| -> Vec<String> {
            let Some((before, after)) = text.rsplit_once("#EXT-X-DISCONTINUITY") else {
                return Vec::new();
            };
            if !before.contains(".ts") {
                return Vec::new();
            }
            let names = after.lines().filter(|l| l.ends_with(".ts"));
            names.map(String::from).collect()
        };
        let deadline = Instant::now() + Duration::from_secs(40);
        let segments = loop {
            let text = std::fs::read_to_string(&s.manifest_path).unwrap_or_default();
            let segments = healed(&text);
            if segments.len() >= 2 {
                break segments;
            }
            assert!(
                Instant::now() < deadline,
                "no decodable output after the switch: {text}"
            );
            assert!(remux.is_active(&s.session_id), "the session ended");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        for name in &segments[..2] {
            let out = tokio::process::Command::new("ffmpeg")
                .args(["-v", "error", "-xerror", "-i"])
                .arg(s.dir.join(name))
                .args(["-map", "0:v:0", "-f", "framecrc", "pipe:1"])
                .output()
                .await
                .unwrap();
            let frames = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| l.starts_with("0,"))
                .count();
            assert!(out.status.success() && frames >= 30, "{name}: {frames}");
        }
        assert_eq!(remux.list().len(), 1, "the viewer's session carried over");
        remux.stop(&s.session_id, "test");
    }

    #[tokio::test]
    async fn clock_resets_keep_the_original_stream_in_sync() {
        // The first splice reproduces the 90 kHz jump 29052540 -> 8591739362
        // reported on a live feed. Repeat that source clock, then jump ahead
        // eight seconds. None of these edits removes a frame of actual content.
        let first = piece("314.906", &[]).await;
        let reset = piece("20.119667", &[]).await;
        let forward = piece("36.119667", &[]).await;
        check_timeline([first, reset.clone(), reset, forward].concat(), 14).await;
    }

    #[tokio::test]
    async fn a_single_damaged_presentation_time_cannot_extend_a_segment() {
        // Only the four-second keyframe's PTS leaps forward. A correction
        // based solely on DTS sees no jump and leaves an hours-long segment.
        let spike = piece(
            "0",
            &["-bsf:v", "setts=pts='PTS+eq(N,120)*495000000':dts=DTS"],
        )
        .await;
        let next = piece("8", &[]).await;
        check_timeline([spike, next].concat(), 6).await;
    }

    async fn check_timeline(bytes: Vec<u8>, segments: usize) {
        let dir = tempfile::tempdir().unwrap();
        let (remux, s) = play(dir.path(), bytes).await;
        // Read only finished segments. Leave the last GOP to the live writer.
        let text = published(&remux, &s, segments).await;
        for duration in text.lines().filter_map(|l| l.strip_prefix("#EXTINF:")) {
            let seconds: f64 = duration.trim_end_matches(',').parse().unwrap();
            assert!(
                (seconds - 2.0).abs() < 0.05,
                "broken segment duration: {seconds}"
            );
        }
        let mut data = Vec::new();
        for n in 0..segments {
            data.extend(std::fs::read(s.dir.join(format!("seg_{n:05}.ts"))).unwrap());
        }
        remux.stop(&s.session_id, "test");
        let clip = dir.path().join("out.ts");
        std::fs::write(&clip, data).unwrap();
        let out = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "packet=stream_index,pts,dts",
                "-of",
                "json",
            ])
            .arg(clip)
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
        let packets: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut video = Vec::new();
        let mut audio = Vec::new();
        for p in packets["packets"].as_array().unwrap() {
            let pts = p["pts"].as_i64().unwrap();
            if p["stream_index"] == 0 {
                video.push((pts, p["dts"].as_i64().unwrap()));
            } else {
                audio.push(pts);
            }
        }
        // 30 fps H.264 and 48 kHz AAC in the 90 kHz transport clock.
        assert_eq!(video.len(), segments * 2 * 30);
        assert!(video.windows(2).all(|p| p[1].1 - p[0].1 == 3000));
        assert!(
            video.windows(2).any(|p| p[1].0 < p[0].0),
            "lost B-frame presentation order"
        );
        video.sort_unstable();
        assert!(video.windows(2).all(|p| p[1].0 - p[0].0 == 3000));
        assert!(
            audio
                .windows(2)
                .all(|p| (1..=3840).contains(&(p[1] - p[0])))
        );
        assert!((audio[0] - video[0].0).abs() < 9000);
        assert!((audio.last().unwrap() - video.last().unwrap().0).abs() < 9000);
    }
}
