use super::*;
use crate::plan::{AudioOp, SubtitleOp, VideoOp};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

fn remux_plan() -> TranscodePlan {
    TranscodePlan::Transcode {
        video: VideoOp::Copy,
        audio: AudioOp::Copy,
        subtitle: SubtitleOp::None,
        segment_format: crate::plan::SegmentFormat::MpegTs,
        audio_index: 0,
        extra_audio: Vec::new(),
        alt_audio: Vec::new(),
        reason: "test".into(),
    }
}

/// Write a shell stub that imitates ffmpeg: it writes a fake index.m3u8 +
/// one segment into the session dir (last arg ending in index.m3u8), then
/// sleeps so the supervisor sees a long-lived child. Only the main HLS
/// pipeline's argv lands in args.txt; the thumbnail/sidecar passes share
/// the dir and would otherwise clobber it. `mode` controls
/// behavior: "run" sleeps forever, "crash_once"/"crash" exit non-zero.
fn write_stub(dir: &std::path::Path, mode: &str) -> PathBuf {
    let path = dir.join("ffmpeg_stub.sh");
    let mut f = std::fs::File::create(&path).unwrap();
    // The stub finds the index.m3u8 path among its args (the final arg)
    // and writes a fake playlist + segment beside it. It also stands in
    // for the one-shot passes (thumbnails, audio renditions), which
    // `start` spawns before the main child: only the MAIN invocation
    // writes pid.txt, args.txt and seg_00000.ts, so a test waiting on one
    // of those is never answered by a pass that merely ran first.
    let script = format!(
        "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             case \"$*\" in *lavfi*libplacebo*) exit 0;; esac\n\
             [ \"$last\" = - ] && exit 1\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             main=no; case \"$last\" in */index.m3u8) main=yes;; esac\n\
             if [ $main = yes ]; then printf '%s' \"$$\" > \"$d/pid.txt\"; fi\n\
             if [ $main = yes ]; then {{ printf '%s\\n' \"$@\"; echo {ARGV_END}; }} > \"$d/args.txt\"; fi\n\
             case \"$last\" in *subtitles.vtt.partial)\n\
               printf 'WEBVTT\\n' > \"$last\"; exit 0;; esac\n\
             printf '#EXTM3U\\n#EXT-X-VERSION:3\\n' > \"$last\"\n\
             case \"$last\" in */audio_*.m3u8) {{ printf '%s\\n' \"$@\"; echo {ARGV_END}; }} > \"$d/audio_args.txt\";; esac\n\
             if [ $main = yes ]; then printf 'seg' > \"$d/seg_00000.ts\"; fi\n\
             if [ \"{mode}\" = crash ]; then exit 1; fi\n\
             sleep 30\n"
    );
    f.write_all(script.as_bytes()).unwrap();
    // Close the fd before chmod/exec to avoid an ETXTBSY race on exec.
    f.sync_all().unwrap();
    drop(f);
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

fn manager_with_stub(tmp: &tempfile::TempDir, stub: PathBuf) -> SessionManager {
    SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 4,
        }),
        stub.to_string_lossy().into_owned(),
        tmp.path().join("sessions"),
        HwEncoder::VideoToolbox, // non-CPU so we don't trip the cpu cap
    )
}

fn opts(input: &str) -> StartOpts {
    StartOpts {
        source_avg_kbps: None,
        client_max_kbps: None,
        media_kind: "movie".into(),
        media_id: 7,
        sub: "plex:42".into(),
        input_path: input.into(),
        plan: remux_plan(),
        start_secs: 0,
        source_codec: None,
        source_profile: None,
        source_odd_size: false,
        source_hdr: false,
        duration_secs: None,
        owner: None,
        device: None,
        subtitle: None,
        audio_tracks: Vec::new(),
        subtitle_tracks: Vec::new(),
    }
}

#[tokio::test]
async fn grant_deadline_while_queued_cannot_create_an_orphan_session() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let options = opts("/lib/queued.mkv");
    let gate = Arc::new(Mutex::new(()));
    mgr.start_gates
        .lock()
        .await
        .insert(SessionManager::coalesce_key(&options), gate.clone());
    let lock = gate.lock().await;
    let until = tokio::time::Instant::now() + Duration::from_millis(50);
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        mgr.start_grant(options, false, Some(until)),
    )
    .await
    .expect("the admission queue must observe the grant deadline");
    assert!(matches!(outcome, Err(StartError::PlanningTimeout)));
    drop(lock);
    assert!(mgr.is_empty().await);
    assert_eq!(mgr.limiter().active(), (0, 0));
}

#[test]
fn dolby_vision_device_errors_are_specific_to_vulkan_initialization() {
    assert!(vulkan_init_failed(
        "[Vulkan @ 0x0] Unable to open the libvulkan library!"
    ));
    assert!(vulkan_init_failed(
        "Failed to set value 'vulkan=vk' for option 'init_hw_device': invalid argument"
    ));
    assert!(!vulkan_init_failed(
        "Failed to set value 'vaapi' for option 'init_hw_device'"
    ));
    assert!(!vulkan_init_failed(
        "title : Unable to open the libvulkan library!"
    ));
}

#[tokio::test]
async fn hot_dirs_are_newest_first_deduped_and_bounded() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));

    mgr.note_hot_dir(PathBuf::from("/media/A")).await;
    mgr.note_hot_dir(PathBuf::from("/media/B")).await;
    assert_eq!(
        mgr.hot_dirs.lock().await.front().unwrap(),
        &PathBuf::from("/media/B"),
        "most-recent dir is warmed first"
    );

    // Re-playing A promotes it to the front WITHOUT a duplicate entry.
    mgr.note_hot_dir(PathBuf::from("/media/A")).await;
    {
        let hot = mgr.hot_dirs.lock().await;
        assert_eq!(hot.front().unwrap(), &PathBuf::from("/media/A"));
        assert_eq!(
            hot.iter()
                .filter(|d| *d == &PathBuf::from("/media/A"))
                .count(),
            1
        );
        assert_eq!(hot.len(), 2);
    }

    // Bounded so an unbounded play history can't grow the queue without limit.
    for i in 0..20 {
        mgr.note_hot_dir(PathBuf::from(format!("/media/s{i}")))
            .await;
    }
    let hot = mgr.hot_dirs.lock().await;
    assert_eq!(hot.len(), 12);
    assert_eq!(hot.front().unwrap(), &PathBuf::from("/media/s19"));
}

// ponytail: 1000x10ms (10s) ceiling, not the prior 200x10ms (2s) — real
// subprocess scheduling under `cargo test`'s full-suite parallelism can
// exceed 2s and flake these polls even though the code under test is
// correct; widen if a loaded CI box still flakes.
async fn wait_for<F>(mut cond: F)
where
    F: FnMut() -> bool,
{
    for _ in 0..1000 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met within timeout");
}

/// Read the pid the stub wrote into the session dir (polling — the stub
/// writes it asynchronously after spawn).
async fn read_stub_pid(dir: &std::path::Path) -> i32 {
    let path = dir.join("pid.txt");
    for _ in 0..1000 {
        if let Ok(s) = std::fs::read_to_string(&path)
            && let Ok(pid) = s.trim().parse::<i32>()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("stub never wrote pid.txt");
}

/// Like [`read_stub_pid`] but waits until pid.txt holds a DIFFERENT pid than
/// `prev`. The pre-respawn clear is now selective (it preserves sidecars and
/// other non-pipeline files, pid.txt among them), so a respawn no longer
/// deletes the previous child's pid.txt before the fresh child overwrites it
/// — a bare re-read can catch the stale value. Poll for the change instead.
async fn read_stub_pid_changed(dir: &std::path::Path, prev: i32) -> i32 {
    let path = dir.join("pid.txt");
    for _ in 0..1000 {
        if let Ok(s) = std::fs::read_to_string(&path)
            && let Ok(pid) = s.trim().parse::<i32>()
            && pid != prev
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("stub never wrote a new pid.txt");
}

/// True while `pid` is signalable. tokio reaps a killed child inside the
/// supervisor's `wait()`, so a dead stub disappears (ESRCH) promptly.
fn process_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[tokio::test]
async fn start_writes_manifest_and_registers_session() {
    let tmp = tempfile::tempdir().unwrap();
    let stub = write_stub(tmp.path(), "run");
    let mgr = manager_with_stub(&tmp, stub);

    let id = mgr.start(opts("/lib/movie.mkv")).await.unwrap();
    assert_eq!(mgr.len().await, 1);

    let manifest = mgr.manifest_path(&id).await.unwrap();
    // The stub writes the playlist asynchronously; poll for it.
    wait_for(|| manifest.exists()).await;
    let body = std::fs::read_to_string(&manifest).unwrap();
    assert!(body.contains("#EXTM3U"), "fake playlist written");

    mgr.stop(&id).await;
    assert!(mgr.is_empty().await);
    // Tmpdir is cleaned on stop.
    assert!(!manifest.exists());
}

#[tokio::test]
async fn start_extracts_sidecar_subtitle_when_index_present() {
    // With a selected subtitle index, start kicks the detached one-shot
    // extraction; the stub (invoked with subtitles.vtt as its last/output
    // arg) writes that file into the session dir. It is served by the same
    // asset route as the segments (subtitles.vtt passes the safe-name gate).
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));

    let mut o = opts("/lib/movie.mkv");
    o.subtitle = Some(SidecarSubtitle {
        source_index: 2,
        language: None,
        forced: false,
    });
    let id = mgr.start(o).await.unwrap();

    let vtt = mgr.asset_path(&id, SIDECAR_SUBTITLE_NAME).await.unwrap();
    wait_for(|| vtt.exists()).await;

    mgr.stop(&id).await;
}

// 2026-11-22: a large remux's sidecar takes ~42 s, so the native master
// leaves its subtitle rendition out on that first play. The cues are
// cached, and the next play (here after a transcoder restart, whose boot
// sweep must keep the cache) has subtitles.vtt the moment start returns.
#[tokio::test]
async fn sidecar_subtitle_is_cached_for_the_next_play() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("movie.mkv");
    std::fs::write(&source, b"source bytes").unwrap();
    let subtitled = || {
        let mut o = opts(&source.to_string_lossy());
        o.subtitle = Some(SidecarSubtitle {
            source_index: 2,
            language: Some("eng".into()),
            forced: false,
        });
        o
    };

    let fast_dir = tmp.path().join("fast");
    std::fs::create_dir_all(&fast_dir).unwrap();
    let first = manager_with_stub(&tmp, write_stub(&fast_dir, "run"));
    let id = first.start(subtitled()).await.unwrap();
    let vtt = first.asset_path(&id, SIDECAR_SUBTITLE_NAME).await.unwrap();
    wait_for(|| vtt.exists()).await;
    let cache = tmp
        .path()
        .join("sessions")
        .join(crate::subcache::SUBCACHE_DIRNAME);
    // The published entry, not the `.json.tmp` an atomic write passes through:
    // stop aborts a store still in flight.
    wait_for(|| {
        std::fs::read_dir(&cache)
            .map(|d| {
                d.flatten()
                    .any(|e| e.path().extension().is_some_and(|x| x == "json"))
            })
            .unwrap_or(false)
    })
    .await;
    first.stop(&id).await;

    // After a restart the extraction would never finish: only the cache can
    // put subtitles.vtt in place.
    let slow_dir = tmp.path().join("slow");
    std::fs::create_dir_all(&slow_dir).unwrap();
    let slow = write_stub(&slow_dir, "run");
    let script = std::fs::read_to_string(&slow).unwrap();
    let never = script.replace(
        "printf 'WEBVTT\\n' > \"$last\"; exit 0;;",
        "sleep 30; exit 0;;",
    );
    assert_ne!(script, never, "the stub's sidecar branch must be replaced");
    std::fs::write(&slow, never).unwrap();
    let second = manager_with_stub(&tmp, slow);
    second.sweep_scratch_on_boot().await;
    assert!(cache.exists(), "the boot sweep keeps the subtitle cache");

    let id = second.start(subtitled()).await.unwrap();
    let vtt = second.asset_path(&id, SIDECAR_SUBTITLE_NAME).await.unwrap();
    assert!(
        vtt.exists(),
        "a cached sidecar is in place before start returns"
    );
    assert_eq!(std::fs::read_to_string(&vtt).unwrap(), "WEBVTT\n");
    second.stop(&id).await;
}

// A title cached by a release that stored one stream per entry keeps its
// subtitle on the next play: the old entry is published at once, and the
// one pass then adds the other streams.
#[tokio::test]
async fn a_single_stream_cache_entry_is_served_before_start_returns() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("movie.mkv");
    std::fs::write(&source, b"source bytes").unwrap();
    let cache = tmp
        .path()
        .join("sessions")
        .join(crate::subcache::SUBCACHE_DIRNAME);
    let old = "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nfrom the old cache\n";
    crate::subcache::store(&cache, &source, 2, old.into()).await;
    // The extraction never finishes here: only the cache can serve.
    let stub = write_stub(tmp.path(), "run");
    let script = std::fs::read_to_string(&stub).unwrap();
    std::fs::write(
        &stub,
        script.replace(
            "printf 'WEBVTT\\n' > \"$last\"; exit 0;;",
            "sleep 30; exit 0;;",
        ),
    )
    .unwrap();
    let mgr = manager_with_stub(&tmp, stub);
    let mut o = opts(&source.to_string_lossy());
    o.subtitle = Some(SidecarSubtitle {
        source_index: 2,
        language: Some("eng".into()),
        forced: false,
    });
    o.subtitle_tracks = vec![
        TextStream {
            index: 2,
            language: Some("eng".into()),
            title: None,
            forced: false,
            sdh: false,
        },
        TextStream {
            index: 3,
            language: Some("spa".into()),
            title: None,
            forced: false,
            sdh: false,
        },
    ];

    let id = mgr.start(o).await.unwrap();

    let vtt = mgr.asset_path(&id, SIDECAR_SUBTITLE_NAME).await.unwrap();
    assert_eq!(std::fs::read_to_string(&vtt).unwrap(), old);
    let (ready, pending) = mgr.subtitles(&id).await.unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].key, "emb-2");
    assert!(pending, "the other stream is still being extracted");
    let track = mgr.subtitle_track_path(&id, "emb-2").await.unwrap();
    assert_eq!(std::fs::read_to_string(track).unwrap(), old);
    assert!(mgr.subtitle_track_path(&id, "emb-3").await.is_none());
    assert!(
        mgr.subtitle_track_path(&id, "../index.m3u8")
            .await
            .is_none()
    );

    mgr.stop(&id).await;
    assert!(mgr.subtitles(&id).await.is_none());
}

#[tokio::test]
async fn start_without_subtitle_index_writes_no_sidecar() {
    // No selected subtitle → no extraction is spawned, so subtitles.vtt is
    // never created even though the main session is fully up.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));

    let id = mgr.start(opts("/lib/movie.mkv")).await.unwrap();
    let vtt = mgr.asset_path(&id, SIDECAR_SUBTITLE_NAME).await.unwrap();

    // Once the main manifest is up the session is fully started; the sidecar
    // must NOT exist (nothing was asked to extract).
    let manifest = mgr.manifest_path(&id).await.unwrap();
    wait_for(|| manifest.exists()).await;
    assert!(!vtt.exists(), "no sidecar without a selected subtitle");

    mgr.stop(&id).await;
}

// 2026-10-26: the warmer walked into `.pokemon_foreign_quarantine` and
// re-read its 288 AVIs every pass.
#[tokio::test]
async fn the_warmer_skips_hidden_folders() {
    let tmp = tempfile::tempdir().unwrap();
    let media = tmp.path().join("media");
    for dir in ["Show/Season 1", ".quarantine/Season 1"] {
        std::fs::create_dir_all(media.join(dir)).unwrap();
    }
    std::fs::write(media.join("Show/Season 1/e1.avi"), b"").unwrap();
    std::fs::write(media.join(".quarantine/Season 1/e1.avi"), b"").unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"))
        .with_media_roots(vec![media.clone()]);

    let files = mgr.collect_video_files().await;
    assert_eq!(
        files,
        vec![media.join("Show/Season 1/e1.avi").to_string_lossy()]
    );
}

#[tokio::test]
async fn start_confines_source_path_to_media_roots() {
    let tmp = tempfile::tempdir().unwrap();
    let media = tmp.path().join("media");
    std::fs::create_dir_all(&media).unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"))
        .with_media_roots(vec![media.clone()]);

    // A path under the configured root is allowed.
    let inside = media.join("movie.mkv");
    let id = mgr
        .start(opts(inside.to_str().unwrap()))
        .await
        .expect("path under media root must be allowed");
    mgr.stop(&id).await;

    // An absolute path outside the root is rejected (would read e.g.
    // /etc/passwd or a Plex token file on the container).
    let err = mgr
        .start(opts("/etc/passwd"))
        .await
        .expect_err("path outside media root must be Forbidden");
    assert!(matches!(err, StartError::Forbidden(_)), "got {err:?}");

    // A `../` traversal that escapes the root is rejected too.
    let escape = media.join("../../etc/passwd");
    let err = mgr
        .start(opts(escape.to_str().unwrap()))
        .await
        .expect_err("../ traversal must be Forbidden");
    assert!(matches!(err, StartError::Forbidden(_)), "got {err:?}");

    assert!(mgr.is_empty().await, "no rejected start may leak a session");
}

#[tokio::test]
async fn start_without_media_roots_allows_any_path() {
    // Confinement is opt-in: with no roots configured the manager preserves
    // the prior behavior (dev / tests pass arbitrary paths).
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr
        .start(opts("/anywhere/at/all.mkv"))
        .await
        .expect("no roots configured => no confinement");
    mgr.stop(&id).await;
}

#[tokio::test]
async fn heartbeat_refreshes_last_seen() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();

    let before = mgr.list().await[0].last_seen;
    // Force a stale last_seen, then heartbeat and confirm it advances past it.
    {
        let mut g = mgr.sessions.lock().await;
        g.get_mut(&id).unwrap().last_seen = before.saturating_sub(100);
    }
    assert!(mgr.heartbeat(&id).await, "live session heartbeat succeeds");
    let after = mgr.list().await[0].last_seen;
    assert!(after >= before, "heartbeat must refresh last_seen");
    mgr.stop(&id).await;
    // A reaped/unknown session reports the death instead of pretending ok.
    assert!(!mgr.heartbeat(&id).await, "dead session heartbeat is false");
}

#[tokio::test]
async fn seek_respawns_with_new_offset() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    // Wait until the first child has written its playlist.
    let manifest = mgr.manifest_path(&id).await.unwrap();
    wait_for(|| manifest.exists()).await;

    assert!(mgr.seek(&id, 120).await, "seek must succeed");
    let info = &mgr.list().await[0];
    assert_eq!(info.start_secs, 120, "seek updates the offset");
    // Session is still alive (respawned), not torn down.
    assert_eq!(mgr.len().await, 1);
    // The respawned child rewrites the cleared playlist.
    wait_for(|| manifest.exists()).await;
    mgr.stop(&id).await;
}

#[tokio::test]
async fn respawn_preserves_one_shot_sidecar_assets() {
    // Regression: a Seek/Crash respawn wiped the WHOLE session dir, deleting
    // the one-shot sidecar assets (subtitles.vtt, thumb_*, audio_*) that only
    // start() produces and a respawn never regenerates — so subtitles /
    // scrub thumbnails / alt-audio silently died for the rest of the session.
    // The pre-respawn clear must remove only the main pipeline's outputs and
    // leave every sidecar intact.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let manifest = mgr.manifest_path(&id).await.unwrap();
    wait_for(|| manifest.exists()).await;
    let dir = manifest.parent().unwrap().to_path_buf();

    // The sidecar assets the one-shot passes would have written, plus a
    // stale main-pipeline segment that the clear MUST remove.
    let vtt = dir.join("subtitles.vtt");
    let track = dir.join(track_file_name("emb-2"));
    std::fs::write(&track, "WEBVTT\n").unwrap();
    let partial = dir.join("subtitles.vtt.partial");
    let thumb = dir.join("thumb_00003.ts");
    let audio_pl = dir.join("audio_1.m3u8");
    let stale_seg = dir.join("seg_00009.ts");
    std::fs::write(&vtt, "WEBVTT\n").unwrap();
    std::fs::write(&partial, "WEBVTT partial\n").unwrap();
    std::fs::write(&thumb, "iframe").unwrap();
    std::fs::write(&audio_pl, "#EXTM3U\n").unwrap();
    std::fs::write(&stale_seg, "old").unwrap();

    assert!(mgr.seek(&id, 120).await, "seek must succeed");
    // The respawn rewrites the playlist; poll until it reappears so the
    // clear has definitely run before we assert.
    wait_for(|| manifest.exists()).await;

    assert!(vtt.exists(), "subtitles.vtt must survive the respawn");
    assert!(track.exists(), "a prepared track must survive the respawn");
    assert!(
        partial.exists(),
        "an in-progress subtitles.vtt.partial must survive the respawn"
    );
    assert!(thumb.exists(), "trickplay thumb must survive the respawn");
    assert!(
        audio_pl.exists(),
        "alt-audio rendition playlist must survive the respawn"
    );
    // The stale main-pipeline segment is still cleared.
    assert!(
        !stale_seg.exists(),
        "a stale seg_*.ts must be removed by the pre-respawn clear"
    );

    mgr.stop(&id).await;
}

#[tokio::test]
async fn seek_terminates_previous_ffmpeg() {
    // Regression: seek used to take the Child out of the session map, but
    // the supervisor held the real handle across wait() — so the "kill"
    // found None and the OLD ffmpeg kept writing absolute-path segments
    // into the freshly-cleared dir alongside the new one. The supervisor
    // must kill the real process before the respawn touches the dir.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let dir = dir.parent().unwrap().to_path_buf();

    let old_pid = read_stub_pid(&dir).await;
    assert!(process_alive(old_pid), "first ffmpeg must be running");

    assert!(mgr.seek(&id, 90).await, "seek must succeed");
    // The first ffmpeg is dead by the time seek returns (kill + reap happen
    // before the respawn's ack); poll defensively for slow reaping.
    wait_for(|| !process_alive(old_pid)).await;

    // Exactly one fresh ffmpeg is running in the cleared dir.
    let new_pid = read_stub_pid_changed(&dir, old_pid).await;
    assert_ne!(new_pid, old_pid, "respawn must be a different process");
    assert!(process_alive(new_pid), "respawned ffmpeg must be running");
    assert_eq!(mgr.list().await[0].start_secs, 90);

    mgr.stop(&id).await;
}

#[tokio::test]
async fn stop_terminates_ffmpeg_and_removes_dir() {
    // Regression: stop() had the same take-from-the-map no-op kill, leaving
    // the encoder running (GPU/CPU + tmpfs writes) with the session gone.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let dir = dir.parent().unwrap().to_path_buf();
    let pid = read_stub_pid(&dir).await;
    assert!(process_alive(pid));

    mgr.stop(&id).await;
    wait_for(|| !process_alive(pid)).await;
    assert!(!dir.exists(), "session dir must be removed after the kill");
    assert!(mgr.is_empty().await);
}

#[tokio::test]
async fn failed_respawn_tears_down_session_at_restart_cap() {
    // Regression: a childless session (failed seek respawn) used to spin at
    // 50ms forever, holding its concurrency Permit. The supervisor must
    // keep retrying under the restart cap and tear the session down at it.
    let tmp = tempfile::tempdir().unwrap();
    let stub = write_stub(tmp.path(), "run");
    let mgr = manager_with_stub(&tmp, stub.clone());
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let manifest = mgr.manifest_path(&id).await.unwrap();
    wait_for(|| manifest.exists()).await;

    // Make every respawn fail: the ffmpeg binary vanishes.
    std::fs::remove_file(&stub).unwrap();
    assert!(
        !mgr.seek(&id, 60).await,
        "seek must report the failed respawn"
    );
    // Cap'd retries (100+200+400ms backoff) then teardown — not an
    // immortal childless session. Poll generously.
    for _ in 0..2000 {
        if mgr.is_empty().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        mgr.is_empty().await,
        "childless session must be torn down at the restart cap"
    );
}

#[tokio::test]
async fn stop_during_crash_backoff_leaves_no_dir() {
    // Regression: the crash-restart path used to clear + recreate the
    // session dir BEFORE re-checking the map, so a stop() landing during
    // the backoff had its dir resurrected behind it — a leak on the
    // bounded /scratch tmpfs. The respawn now re-checks the map around the
    // dir work and cleans up when it lost the race.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "crash"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let dir = dir.parent().unwrap().to_path_buf();

    // Stop while the crashing child's supervisor is somewhere in its
    // crash → backoff → respawn cycle.
    mgr.stop(&id).await;
    assert!(mgr.is_empty().await);

    // Give any in-flight respawn time to finish losing the race, then the
    // dir must be gone (and stay gone).
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert!(!dir.exists(), "stopped session's dir must not be recreated");
}

#[tokio::test]
async fn duplicate_grant_coalesces_onto_one_session_no_orphan() {
    // Two IDENTICAL grants (same kind/id/sub/path/offset) back-to-back —
    // e.g. a double-tap, or the app re-requesting a title whose previous
    // session is still draining. They must COALESCE onto a single live
    // session: the second returns the first's id, spawns no second ffmpeg,
    // and burns no second concurrency slot. (Previously they minted two
    // distinct sessions; with DV on the single CPU slot that 503'd the
    // user's own re-tap as "temporarily unavailable".)
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let a = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let b = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    assert_eq!(a, b, "identical grants must coalesce to the same session");
    assert_eq!(mgr.len().await, 1, "no second session is created");

    // One encoder, one slot — nothing orphaned.
    let dir_a = mgr.manifest_path(&a).await.unwrap();
    let pid_a = read_stub_pid(dir_a.parent().unwrap()).await;
    assert!(process_alive(pid_a));
    assert_eq!(mgr.limiter().active().0, 1, "exactly one slot held");

    mgr.stop(&a).await;
    wait_for(|| !process_alive(pid_a)).await;
    assert!(mgr.is_empty().await);
    assert_eq!(mgr.limiter().active(), (0, 0), "the single slot is freed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_thumbnail_misses_convert_once() {
    // A burst of requests for one thumbnail must not start an ffmpeg each
    // (the conversions bypass the transcode caps): they queue, the rest
    // find the JPEG already made.
    let tmp = tempfile::tempdir().unwrap();
    let stub = tmp.path().join("jpg_stub.sh");
    std::fs::write(
        &stub,
        "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             [ \"$last\" = - ] && exit 1\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             case \"$last\" in *.partial)\n\
               echo x >> \"$d/jpg_calls\"; sleep 0.2; printf JPEG > \"$last\"; exit 0;; esac\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             sleep 30\n",
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mgr = Arc::new(manager_with_stub(&tmp, stub));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let ts = mgr.asset_path(&id, "thumb_00001.ts").await.unwrap();
    std::fs::write(&ts, b"ts").unwrap();

    let mut set = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let (mgr, id) = (mgr.clone(), id.clone());
        set.spawn(async move { mgr.thumb_jpeg(&id, "thumb_00001.jpg").await });
    }
    while let Some(ok) = set.join_next().await {
        assert!(ok.unwrap(), "every request gets the thumbnail");
    }
    let calls = std::fs::read_to_string(ts.with_file_name("jpg_calls"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(calls, 1, "20 concurrent misses ran {calls} conversions");
    mgr.stop(&id).await;
}

#[tokio::test]
async fn same_offset_grant_with_other_options_supersedes_instead_of_reusing() {
    // A Quality change re-granted at the same second, or another client
    // whose plan differs (alt-audio renditions vs not), must not be handed
    // the live session built for the old options.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let a = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let mut capped = opts("/lib/a.mkv");
    capped.client_max_kbps = Some(4_000);
    let b = mgr.start(capped.clone()).await.unwrap();
    assert_ne!(
        a, b,
        "a new bitrate cap must not reuse the uncapped session"
    );
    assert_eq!(
        mgr.len().await,
        1,
        "the old session is superseded, not kept"
    );

    let mut other_plan = capped;
    if let TranscodePlan::Transcode { reason, .. } = &mut other_plan.plan {
        *reason = "other".into();
    }
    let c = mgr.start(other_plan).await.unwrap();
    assert_ne!(b, c, "a different plan must not reuse the session");
    assert_eq!(mgr.len().await, 1);
    mgr.stop(&c).await;
}

#[tokio::test]
async fn distinct_titles_in_same_second_get_distinct_sessions_no_orphan() {
    // The orphan-prevention property still holds for genuinely DIFFERENT
    // titles started in the same wall-clock second: the monotonic sequence
    // suffix makes their ids unique, so neither map insert displaces the
    // other (which would orphan a still-encoding ffmpeg).
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let a = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let b = mgr.start(opts("/lib/b.mkv")).await.unwrap();
    assert_ne!(a, b, "distinct titles must mint distinct ids");
    assert_eq!(mgr.len().await, 2, "both sessions must be live");

    let dir_a = mgr.manifest_path(&a).await.unwrap();
    let dir_b = mgr.manifest_path(&b).await.unwrap();
    assert_ne!(dir_a, dir_b);
    let pid_a = read_stub_pid(dir_a.parent().unwrap()).await;
    let pid_b = read_stub_pid(dir_b.parent().unwrap()).await;
    assert_ne!(pid_a, pid_b);
    assert!(process_alive(pid_a) && process_alive(pid_b));

    mgr.stop(&a).await;
    wait_for(|| !process_alive(pid_a)).await;
    assert!(process_alive(pid_b), "stopping a must not touch b");
    mgr.stop(&b).await;
    wait_for(|| !process_alive(pid_b)).await;
    assert!(mgr.is_empty().await);
}

#[tokio::test]
async fn stop_kills_a_running_sidecar_job() {
    // 2026-10-16 review item 18: detached sidecar passes (subtitles, thumbs,
    // alt audio) ran on tasks stop() never reached, so they kept demuxing
    // the source after the session was gone.
    let tmp = tempfile::tempdir().unwrap();
    let stub = tmp.path().join("ffmpeg_slow_sidecar.sh");
    std::fs::write(
        &stub,
        "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             [ \"$last\" = - ] && exit 1\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             case \"$last\" in *subtitles.vtt.partial)\n\
               echo $$ > \"$d/sidecar.pid\"; exec sleep 30;; esac\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             sleep 30\n",
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mgr = manager_with_stub(&tmp, stub);
    let mut o = opts("/lib/a.mkv");
    o.subtitle = Some(SidecarSubtitle {
        source_index: 2,
        language: None,
        forced: false,
    });
    let id = mgr.start(o).await.unwrap();
    let dir = mgr
        .manifest_path(&id)
        .await
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let pid_file = dir.join("sidecar.pid");
    wait_for(|| std::fs::read_to_string(&pid_file).is_ok_and(|p| !p.trim().is_empty())).await;
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    mgr.stop(&id).await;
    wait_for(|| !process_alive(pid)).await;
}

#[tokio::test]
async fn crash_respawn_keeps_finished_segments_and_marks_the_seam() {
    // 2026-10-16 review item 16: crash recovery deleted every segment and
    // resumed at the encoder frontier, so a player behind it 404'd (native)
    // or jumped minutes ahead (web). Finished segments are the same
    // timeline and stay; only the unlisted, half-written newest one goes.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let dir = mgr
        .manifest_path(&id)
        .await
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    wait_for(|| dir.join("args.txt").exists()).await;
    std::fs::remove_file(dir.join("args.txt")).unwrap();
    let mut listed = String::from("#EXTM3U\n");
    for i in 10..16u64 {
        std::fs::write(dir.join(format!("seg_{i:05}.ts")), b"seg").unwrap();
        if i < 15 {
            listed.push_str(&format!("#EXTINF:2.0,\nseg_{i:05}.ts\n"));
        }
    }
    std::fs::write(dir.join("index.m3u8"), listed).unwrap();

    let Respawn::Ok(mut child) = mgr.respawn(&id, RespawnMode::Crash).await else {
        panic!("crash respawn failed")
    };
    for i in 10..15 {
        assert!(
            dir.join(format!("seg_{i:05}.ts")).exists(),
            "finished segment {i} must survive"
        );
    }
    assert!(
        !dir.join("seg_00015.ts").exists(),
        "the half-written segment is re-encoded"
    );
    let args = wait_for_args(&dir.join("args.txt"), |a| {
        a.iter().any(|s| s == "-start_number")
    })
    .await
    .join("\n");
    // An appending ffmpeg numbers from -start_number plus parsed segments: 10 + 5.
    assert!(args.contains("-start_number\n10\n"), "{args}");
    assert!(args.contains("append_list"), "{args}");
    assert_eq!(mgr.sessions.lock().await[&id].crash_junctions, vec![15]);
    kill_child(&mut child, &id).await;
    mgr.stop(&id).await;
}

#[tokio::test]
async fn duplicate_grant_at_an_off_grid_offset_coalesces() {
    // 2026-10-16 review item 15: the session stored the offset rounded to
    // the segment grid (125 -> 124) and compared it with the requested
    // one, so an identical resume grant read as a new offset and stopped
    // the live session instead of reusing it.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let resume = || StartOpts {
        start_secs: 125,
        ..encode_opts_id("/lib/a.mkv", 7)
    };
    let a = mgr.start(resume()).await.unwrap();
    let b = mgr.start(resume()).await.unwrap();
    assert_eq!(
        a, b,
        "an identical off-grid resume grant must reuse the session"
    );
    assert_eq!(mgr.len().await, 1);
    mgr.stop(&a).await;
}

#[tokio::test]
async fn a_holders_stop_leaves_the_session_to_the_others() {
    // Identical grants share a session, and nothing tells a retry from a
    // second device of the same account, so each grant is a holder: one
    // of them stopping must not end the session for the other.
    // (2026-12-26: a second device's stop ended the film on an Apple TV.)
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let tv = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let phone = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    assert_eq!(tv, phone, "identical grants share one session");
    let dir = mgr.manifest_path(&tv).await.unwrap();
    let pid = read_stub_pid(dir.parent().unwrap()).await;

    mgr.release(&phone).await;
    assert!(process_alive(pid), "the encoder keeps running for the TV");
    assert!(
        mgr.heartbeat(&tv).await,
        "and the TV's session is still there"
    );
    assert_eq!(mgr.limiter().active().0, 1);

    mgr.release(&tv).await;
    wait_for(|| !process_alive(pid)).await;
    assert!(mgr.is_empty().await, "the last holder's stop ends it");
    assert_eq!(mgr.limiter().active(), (0, 0), "and frees its slot");
    mgr.release(&tv).await; // stopping a session that is gone is a no-op
}

#[tokio::test]
async fn a_lone_holders_stop_frees_the_slot_at_once() {
    // One client, one grant, one stop: nothing waits for the idle reap.
    // ONE slot in the house, so a slot still held would refuse the next
    // title.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 1,
            max_cpu: 1,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        HwEncoder::VideoToolbox,
    );
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    mgr.release(&id).await;
    assert!(mgr.is_empty().await);
    let next = mgr
        .start(opts("/lib/c.mkv"))
        .await
        .expect("the slot is free for the next title");
    mgr.stop(&next).await;
}

#[tokio::test]
async fn a_holder_that_never_stops_is_ended_by_the_idle_reap() {
    // A client granted twice that stops once (a reply it never saw, a
    // crash and a reopen) leaves a holder nobody will give up. The session
    // then lasts until the idle reap, like any abandoned one, and no
    // longer.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    mgr.start(opts("/lib/a.mkv")).await.unwrap();
    mgr.release(&id).await;
    assert_eq!(mgr.len().await, 1, "one holder is still counted");

    mgr.age_for_test(&id, IDLE_TIMEOUT.as_secs() + 1).await;
    assert_eq!(mgr.sweep_idle().await, vec![id]);
    assert!(mgr.is_empty().await);
    assert_eq!(mgr.limiter().active(), (0, 0));
}

#[tokio::test]
async fn a_coalesced_grant_is_a_sign_of_life() {
    // A grant that joins a session one second from its idle reap must not
    // have it reaped before the new client's first request.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    mgr.age_for_test(&id, IDLE_TIMEOUT.as_secs() - 1).await;
    assert_eq!(mgr.start(opts("/lib/a.mkv")).await.unwrap(), id);
    mgr.age_for_test(&id, 2).await;
    assert!(mgr.sweep_idle().await.is_empty());
    mgr.stop(&id).await;
}

#[tokio::test]
async fn a_grant_does_not_join_a_session_its_last_holder_left() {
    // Between the last holder's stop and the teardown the session is
    // still in the map. A grant landing then gets a session of its own,
    // never an id that is about to die.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let leaving = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    mgr.sessions.lock().await.get_mut(&leaving).unwrap().holders = 0;
    let fresh = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    assert_ne!(leaving, fresh);
    mgr.stop(&leaving).await;
    mgr.stop(&fresh).await;
}

#[tokio::test]
async fn a_supersede_ends_a_session_whatever_its_holders() {
    // A grant at another offset still takes the slot of the session it
    // supersedes when two grants hold that one: with one CPU slot, a
    // session left running would refuse the new grant.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 1,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        HwEncoder::Cpu,
    );
    let first = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let again = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
    assert_eq!(first, again);
    let resumed = StartOpts {
        start_secs: 120,
        ..encode_opts_id("/lib/a.mkv", 7)
    };
    let second = mgr
        .start(resumed)
        .await
        .expect("a new offset supersedes a session two grants hold");
    assert_ne!(first, second);
    assert_eq!(mgr.len().await, 1);
    assert_eq!(mgr.limiter().active(), (1, 1));
    mgr.stop(&second).await;
}

#[tokio::test]
async fn regrant_at_new_offset_supersedes_stale_session_freeing_the_slot() {
    // A re-open of the SAME title at a DIFFERENT resume offset (the user
    // backed out mid-watch, then resumed) must SUPERSEDE the stale session:
    // stop it (freeing its slot) and start fresh at the new offset — never
    // 503 against a single CPU slot the abandoned session still pins. Use
    // max_cpu=1 with a CPU re-encode so a leaked slot would force Busy.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 1,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        HwEncoder::Cpu,
    );
    let first = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let resumed = StartOpts {
        start_secs: 120,
        source_profile: None,
        source_odd_size: false,
        source_hdr: false,
        ..encode_opts_id("/lib/a.mkv", 7)
    };
    let second = mgr
        .start(resumed)
        .await
        .expect("resume at a new offset must supersede, not 503");
    assert_ne!(first, second, "supersede starts a fresh session");
    assert_eq!(mgr.len().await, 1, "the stale session was stopped");
    assert_eq!(
        mgr.limiter().active(),
        (1, 1),
        "exactly one CPU slot held after supersede"
    );
    mgr.stop(&second).await;
}

/// `opts` as granted to the paired device `device`.
fn on_device(device: &str, opts: StartOpts) -> StartOpts {
    StartOpts {
        device: Some(device.into()),
        ..opts
    }
}

#[tokio::test]
async fn another_device_resuming_elsewhere_leaves_the_first_devices_session() {
    // 2026-12-26: a phone that opened the film an Apple TV was playing, at
    // another resume point, superseded the TV's session and ended the
    // film there. A supersede is within one device: the phone gets a
    // session of its own.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let tv = mgr
        .start(on_device("tv", opts("/lib/a.mkv")))
        .await
        .unwrap();
    let dir = mgr.manifest_path(&tv).await.unwrap();
    let pid = read_stub_pid(dir.parent().unwrap()).await;

    let resumed = StartOpts {
        start_secs: 120,
        ..opts("/lib/a.mkv")
    };
    let phone = mgr.start(on_device("phone", resumed)).await.unwrap();
    assert_ne!(tv, phone, "the phone plays a session of its own");
    // Other options (a bitrate cap) are another plan, not a supersede.
    let capped = StartOpts {
        client_max_kbps: Some(2_000),
        ..opts("/lib/a.mkv")
    };
    let tablet = mgr.start(on_device("tablet", capped)).await.unwrap();
    assert_eq!(mgr.len().await, 3, "nobody's session was replaced");
    assert!(process_alive(pid), "the TV's encoder keeps running");
    assert!(mgr.heartbeat(&tv).await, "and its session is still there");
    for id in [tv, phone, tablet] {
        mgr.stop(&id).await;
    }
}

#[tokio::test]
async fn two_devices_granted_alike_do_not_share_a_session() {
    // Identical grants from two devices used to be handed one session, so
    // a scrub on one (a backfill restarts the encoder) moved the stream
    // under the other. Each device has its own encoder to restart, and
    // its stop ends its own session at once.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let tv = mgr
        .start(on_device("tv", opts("/lib/a.mkv")))
        .await
        .unwrap();
    let phone = mgr
        .start(on_device("phone", opts("/lib/a.mkv")))
        .await
        .unwrap();
    assert_ne!(tv, phone, "one session per device");
    let pid_of = async |id: &str| {
        let dir = mgr.manifest_path(id).await.unwrap();
        read_stub_pid(dir.parent().unwrap()).await
    };
    let (tv_pid, phone_pid) = (pid_of(&tv).await, pid_of(&phone).await);
    assert_ne!(tv_pid, phone_pid, "and one encoder per device");
    assert_eq!(mgr.limiter().active().0, 2);

    assert!(
        mgr.seek(&phone, 300).await,
        "the phone moves its own encoder"
    );
    assert_eq!(pid_of(&tv).await, tv_pid, "the TV's was not restarted");

    mgr.release(&phone).await;
    assert_eq!(mgr.len().await, 1, "the phone's stop ends its session");
    assert!(process_alive(tv_pid), "and leaves the TV's running");
    assert_eq!(mgr.limiter().active().0, 1);
    mgr.stop(&tv).await;
}

#[tokio::test]
async fn a_second_device_is_refused_when_no_slot_is_free_and_the_first_plays_on() {
    // ONE CPU slot and a CPU re-encode. The second device's grant used to
    // take the slot by superseding the first device's session; now it is
    // refused as busy (503 transcoder_busy on the route), like a grant
    // for any other title, and the first device plays on.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 1,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        HwEncoder::Cpu,
    );
    let tv = mgr
        .start(on_device("tv", encode_opts_id("/lib/a.mkv", 7)))
        .await
        .unwrap();
    let dir = mgr.manifest_path(&tv).await.unwrap();
    let pid = read_stub_pid(dir.parent().unwrap()).await;

    let resumed = StartOpts {
        start_secs: 120,
        ..encode_opts_id("/lib/a.mkv", 7)
    };
    let err = mgr.start(on_device("phone", resumed)).await.unwrap_err();
    assert!(
        matches!(err, StartError::Busy(Busy { cpu_cap: true })),
        "the second device is told the house is full: {err:?}"
    );
    assert!(process_alive(pid), "the TV's encoder keeps running");
    assert!(mgr.heartbeat(&tv).await);
    assert_eq!(mgr.len().await, 1);
    assert_eq!(mgr.limiter().active(), (1, 1));
    mgr.stop(&tv).await;
}

#[tokio::test]
async fn one_device_still_reuses_and_supersedes_its_own_session() {
    // Within a device nothing changes: a repeated grant reuses the
    // session, and one at a new offset replaces it and takes its slot.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 1,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        HwEncoder::Cpu,
    );
    let tv = || on_device("tv", encode_opts_id("/lib/a.mkv", 7));
    let first = mgr.start(tv()).await.unwrap();
    assert_eq!(mgr.start(tv()).await.unwrap(), first, "a retry reuses it");
    let resumed = StartOpts {
        start_secs: 120,
        ..tv()
    };
    let second = mgr
        .start(resumed)
        .await
        .expect("the device's own new offset supersedes, not 503");
    assert_ne!(first, second);
    assert_eq!(mgr.len().await, 1);
    assert_eq!(mgr.limiter().active(), (1, 1));
    mgr.stop(&second).await;
}

#[tokio::test]
async fn a_grant_naming_no_device_leaves_a_devices_session_alone() {
    // A browser's cookie session names no device. Its grant shares and
    // supersedes among grants like it, as before, and never touches the
    // session of a paired device.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let tv = mgr
        .start(on_device("tv", opts("/lib/a.mkv")))
        .await
        .unwrap();
    let browser = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    assert_ne!(tv, browser, "the browser does not join the TV's session");
    let other_tab = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    assert_eq!(browser, other_tab, "two grants without a device share");

    let resumed = || StartOpts {
        start_secs: 120,
        ..opts("/lib/a.mkv")
    };
    let moved = mgr.start(resumed()).await.unwrap();
    assert_ne!(moved, browser);
    assert_eq!(mgr.len().await, 2, "the browser's own session was replaced");
    assert!(mgr.heartbeat(&tv).await, "the TV's was not");

    // And the TV's grant at that offset does not join the browser's.
    let tv_again = mgr.start(on_device("tv", resumed())).await.unwrap();
    assert_ne!(tv_again, moved);
    assert!(!mgr.heartbeat(&tv).await, "it replaced the TV's own");
    mgr.stop(&moved).await;
    mgr.stop(&tv_again).await;
}

#[test]
fn a_framecrc_listing_gives_the_first_packets_time() {
    let listing = "#software: Lavf61.7.100\n#tb 0: 1/1000\n#media_type 0: video\n\
                       0,       8250,       8333,       41,     1234, 0x1\n";
    assert_eq!(first_packet_secs(listing), Some(8.333));
    assert_eq!(first_packet_secs("#tb 0: 1/1000\n"), None);
    assert_eq!(first_packet_secs(""), None);
}

const DYING_PLAYLIST: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n\
        #EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n\
        #EXTINF:2.000000,\nseg_00000.ts\n#EXTINF:2.000000,\nseg_00001.ts\n\
        #EXTINF:2.000000,\nseg_00002.ts\n#EXTINF:1.107000,\nseg_00003.ts\n#EXT-X-ENDLIST\n";

#[test]
fn damage_cut_drops_the_dying_segment_and_the_one_before_it() {
    // What ffmpeg leaves when it dies on a damaged packet 1.1 s into
    // segment 3 (shape captured from rig case t-corrupt-packets-mkv).
    let cut = plan_damage_cut(DYING_PLAYLIST, 0, None);
    let kept = cut.playlist.expect("segments 0 and 1 stay");
    assert!(
        kept.ends_with("#EXTINF:2.000000,\nseg_00001.ts\n"),
        "{kept}"
    );
    assert!(!kept.contains("seg_00002.ts"), "{kept}");
    assert!(!kept.contains("ENDLIST"), "{kept}");
    // Resume exactly where the kept media ends: nothing is skipped.
    assert_eq!(cut.kept_secs, 4.0);
}

#[test]
fn damage_cut_never_replaces_a_segment_a_client_fetched() {
    // Segment 2 was fetched: only the dying segment 3 is written again.
    let cut = plan_damage_cut(DYING_PLAYLIST, 0, Some(2));
    let kept = cut.playlist.unwrap();
    assert!(kept.ends_with("seg_00002.ts\n"), "{kept}");
    assert_eq!(cut.kept_secs, 6.0);
    // Even the dying segment was fetched: every entry stays as it is,
    // only ENDLIST goes, and the resume is the end of what was written
    // (to the millisecond, so nothing is skipped or repeated).
    let cut = plan_damage_cut(DYING_PLAYLIST, 0, Some(3));
    let kept = cut.playlist.unwrap();
    assert!(
        kept.ends_with("#EXTINF:1.107000,\nseg_00003.ts\n"),
        "{kept}"
    );
    assert!(!kept.contains("ENDLIST"), "{kept}");
    assert!((cut.kept_secs - 7.107).abs() < 1e-9, "{}", cut.kept_secs);
}

#[test]
fn damage_cut_leaves_an_earlier_childs_segments_alone() {
    // The current child began at segment 3 (an earlier respawn): the cut
    // stops there, and only this child's media counts toward the resume.
    let cut = plan_damage_cut(DYING_PLAYLIST, 3, None);
    assert!(cut.playlist.unwrap().ends_with("seg_00002.ts\n"));
    assert_eq!(cut.kept_secs, 0.0);
    let cut = plan_damage_cut(DYING_PLAYLIST, 1, None);
    assert!(cut.playlist.unwrap().ends_with("seg_00001.ts\n"));
    assert_eq!(cut.kept_secs, 2.0);
}

#[test]
fn damage_cut_of_a_first_segment_death_starts_over() {
    // Rig case t-corrupt-keyframe-mkv: the child dies 0.12 s into
    // segment 1, and the damage began in segment 0.
    let text = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:2.000000,\nseg_00000.ts\n\
                    #EXTINF:0.123000,\nseg_00001.ts\n#EXT-X-ENDLIST\n";
    assert_eq!(
        plan_damage_cut(text, 0, None),
        DamageCut {
            playlist: None,
            kept_secs: 0.0
        }
    );
    // No playlist at all (died before listing anything).
    assert_eq!(
        plan_damage_cut("", 0, None),
        DamageCut {
            playlist: None,
            kept_secs: 0.0
        }
    );
}

/// Stub ffmpeg for the damage tests: its FIRST run leaves what a
/// copy-remux leaves when it dies on a damaged packet (four listed
/// segments, the last truncated, ENDLIST, the stderr line, exit 183);
/// every later run records its argv in `args2.txt` and stays up.
fn write_damage_stub(dir: &std::path::Path) -> PathBuf {
    // ffmpeg 6.1: the muxer's line, exit 183 (AVERROR_INVALIDDATA).
    write_damage_stub_as(
        dir,
        "echo '[mpegts @ 0x1] Error applying bitstream filters to an output packet for stream #0: Invalid data found when processing input' >&2",
        183,
    )
}

/// `on_death` is shell run by the first child just before it exits with
/// `exit` (what it prints on stderr).
fn write_damage_stub_as(dir: &std::path::Path, on_death: &str, exit: i32) -> PathBuf {
    let path = dir.join("ffmpeg_damage_stub.sh");
    let script = "#!/bin/sh\n\
            for a in \"$@\"; do last=\"$a\"; done\n\
            [ \"$last\" = - ] && exit 1\n\
            d=$(dirname \"$last\")\n\
            mkdir -p \"$d\"\n\
            case \"$last\" in */index.m3u8) ;; *) exit 0;; esac\n\
            if [ -f \"$d/ran_once\" ]; then\n\
              { printf '%s\\n' \"$@\"; echo --argv-end--; } > \"$d/args2.txt\"\n\
              sleep 30\n\
              exit 0\n\
            fi\n\
            for i in 0 1 2 3; do printf 'seg' > \"$d/seg_0000$i.ts\"; done\n\
            printf '#EXTM3U\\n#EXT-X-PLAYLIST-TYPE:EVENT\\n#EXTINF:2.000000,\\nseg_00000.ts\\n#EXTINF:2.000000,\\nseg_00001.ts\\n#EXTINF:2.000000,\\nseg_00002.ts\\n#EXTINF:1.107000,\\nseg_00003.ts\\n#EXT-X-ENDLIST\\n' > \"$last\"\n\
            if [ -f \"$d/../hold\" ]; then while [ -f \"$d/../hold\" ]; do sleep 0.02; done; fi\n\
            touch \"$d/ran_once\"\n\
            ON_DEATH\n\
            exit EXIT_CODE\n"
            .replace("ON_DEATH", on_death)
            .replace("EXIT_CODE", &exit.to_string());
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(script.as_bytes()).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

fn h264_remux_opts(input: &str) -> StartOpts {
    StartOpts {
        source_codec: Some("h264".into()),
        ..remux_opts_id(input, 7)
    }
}

#[tokio::test]
async fn a_healthy_copy_remux_argv_is_what_it_always_was() {
    // The damage handling must cost an undamaged title nothing: same
    // argv as `ffmpeg_args_for` builds, stream copy both ways.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    let args = wait_for_args(&dir.join("args.txt"), |a| a.iter().any(|s| s == "-i")).await;
    let expected = ffmpeg_args_for(&ArgSpec {
        plan: &remux_plan(),
        input: "/lib/a.mkv",
        session_dir: &dir.to_string_lossy(),
        start_secs: 0,
        keyframe_secs: None,
        encoder: HwEncoder::VideoToolbox,
        hw_decode: false,
        source_codec: Some("h264"),
        media_kind: "movie",
        start_number: 0,
        source_avg_kbps: None,
        client_max_kbps: None,
        source_odd_size: false,
        fill_missing_ts: false,
        start_millis: 0,
    });
    assert_eq!(args, expected);
    assert!(args.join(" ").contains("-c:v copy -c:a copy"));
    mgr.stop(&id).await;
}

async fn session_dir(mgr: &SessionManager, id: &str) -> PathBuf {
    mgr.manifest_path(id)
        .await
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[tokio::test]
async fn damaged_copy_is_respawned_tolerant_from_the_damaged_segment() {
    // Rig cases t-corrupt-packets-mkv / t-corrupt-keyframe-mkv. Before:
    // the respawn kept the truncated segment, skipped to the next 2 s
    // boundary with the SAME argv, and died again.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
        .await
        .join("\n");
    // Resumes where the kept segments (0 and 1) end, not a segment later.
    assert!(args.contains("-ss\n4\n"), "{args}");
    // Video and audio are decoded and re-encoded (the stub manager's
    // encoder is VideoToolbox), appending to the playlist.
    assert!(args.contains("-c:v\nh264_videotoolbox\n"), "{args}");
    assert!(!args.contains("-c:v\ncopy"), "{args}");
    assert!(args.contains("-c:a\naac\n"), "{args}");
    assert!(args.contains("append_list"), "{args}");
    // The damaged tail is off the playlist and off the disk.
    let playlist = std::fs::read_to_string(dir.join("index.m3u8")).unwrap();
    assert!(playlist.ends_with("seg_00001.ts\n"), "{playlist}");
    assert!(!playlist.contains("ENDLIST"), "{playlist}");
    assert!(dir.join("seg_00001.ts").exists());
    assert!(!dir.join("seg_00002.ts").exists());
    assert!(!dir.join("seg_00003.ts").exists());
    // Admitted as a copy (no CPU slot), it now counts as a CPU transcode
    // (VideoToolbox is not the full-HW pipeline), and frees both on stop.
    assert_eq!(mgr.limiter.active(), (1, 1));
    mgr.stop(&id).await;
    assert_eq!(mgr.limiter.active(), (0, 0));
}

// A warm resume copies from its keyframe exactly (-ss keyframe - 2 ms,
// -copypriorss 0), so that keyframe is where a repair counts on from: not
// the whole second the session records, and not what ffmpeg lands on when
// asked for that second.
#[tokio::test]
async fn a_repair_of_a_warm_resume_counts_on_from_its_keyframe() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
    let input = tmp.path().join("warm.mkv");
    std::fs::write(&input, b"x").unwrap();
    crate::keyframes::seed_for_test(
        &mgr.cache_root,
        &input,
        vec![0.0, 2.5, 5.25, 7.75, 10.5, 13.0, 15.5, 18.0],
    )
    .await;
    let id = mgr
        .start(StartOpts {
            start_secs: 6,
            duration_secs: Some(20),
            ..h264_remux_opts(input.to_str().unwrap())
        })
        .await
        .unwrap();
    let dir = session_dir(&mgr, &id).await;
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
    // The copy began at 5.25 s, as segment 2. The stub lists segments 0
    // to 3, none of them this child's to keep, so the repair starts where
    // the copy did: 5.25 s, not the 6 s the session records.
    let ss = args[args.iter().position(|s| s == "-ss").expect("-ss") + 1].clone();
    assert_eq!(ss, "5.250", "{args:?}");
    mgr.stop(&id).await;
}

#[tokio::test]
async fn damage_is_recognised_when_ffmpeg_5_1_exits_1() {
    // ffmpeg 5.1.9 (Debian bookworm, what production runs) exits 1 on the
    // rig's damaged fixtures, not 183, and ends with this line. Without
    // the stderr check the repair would never run there.
    let tmp = tempfile::tempdir().unwrap();
    let stub = write_damage_stub_as(
        tmp.path(),
        "echo 'av_interleaved_write_frame(): Invalid data found when processing input' >&2",
        1,
    );
    let mgr = manager_with_stub(&tmp, stub);
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
        .await
        .join("\n");
    assert!(args.contains("-ss\n4\n"), "{args}");
    assert!(args.contains("-c:v\nh264_videotoolbox\n"), "{args}");
    assert!(args.contains("-c:a\naac\n"), "{args}");
    let playlist = std::fs::read_to_string(dir.join("index.m3u8")).unwrap();
    assert!(playlist.ends_with("seg_00001.ts\n"), "{playlist}");
    mgr.stop(&id).await;
    assert!(mgr.stderr_watch.lock().unwrap().is_empty());
}

#[tokio::test]
async fn damage_is_not_repaired_under_a_whole_title_playlist() {
    // A native client that already holds the synthesized whole-title
    // playlist (keyframe grid, never re-read) must not get 2 s re-encoded
    // segments under the names it was promised: the session keeps the
    // plain crash respawn, a stream copy.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("sessions")).unwrap();
    let hold = tmp.path().join("sessions").join("hold");
    std::fs::write(&hold, b"").unwrap();
    let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    wait_for(|| dir.join("index.m3u8").exists()).await;
    mgr.sessions
        .lock()
        .await
        .get_mut(&id)
        .unwrap()
        .whole_title_playlist_served = true;
    std::fs::remove_file(&hold).unwrap();
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
        .await
        .join("\n");
    assert!(args.contains("-c:v\ncopy\n-c:a\ncopy\n"), "{args}");
    let guard = mgr.sessions.lock().await;
    let s = guard.get(&id).expect("session still there");
    assert!(!s.tolerant);
    assert!(!s._permit.as_ref().unwrap().is_cpu());
    drop(guard);
    mgr.stop(&id).await;
}

#[test]
fn endlist_is_removed_and_nothing_else() {
    let live = b"#EXTM3U\n#EXTINF:2.0,\nseg_00000.ts\n".to_vec();
    assert_eq!(without_endlist(live.clone()), live);
    let mut ended = live.clone();
    ended.extend_from_slice(b"#EXT-X-ENDLIST\n");
    assert_eq!(without_endlist(ended), live);
}

#[tokio::test]
async fn damage_repair_keeps_an_announced_segment_before_the_client_fetches_it() {
    let tmp = tempfile::tempdir().unwrap();
    let hold = tmp.path().join("sessions/hold");
    std::fs::create_dir_all(hold.parent().unwrap()).unwrap();
    std::fs::write(&hold, b"").unwrap();
    let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
    let id = mgr.start(h264_remux_opts("/lib/movie.mkv")).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    let path = dir.join("index.m3u8");
    wait_for(|| std::fs::read_to_string(&path).is_ok_and(|s| s.contains("#EXT-X-ENDLIST"))).await;
    // First read announces segment 2. Even before a GET for its bytes,
    // its discontinuity sequence is part of the client's timeline.
    let growing = DYING_PLAYLIST.split_once("#EXTINF:1.107").unwrap().0;
    std::fs::write(&path, growing).unwrap();
    let read = async || String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
    assert_eq!(read().await, growing);
    std::fs::write(&path, DYING_PLAYLIST).unwrap();
    std::fs::remove_file(&hold).unwrap();
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
    assert!(args.join("\n").contains("-ss\n6\n"), "{args:?}");
    assert_eq!(read().await, growing);
    assert!(dir.join("seg_00002.ts").exists());
    mgr.stop(&id).await;
}

#[tokio::test]
async fn a_dying_childs_endlist_is_never_served() {
    // The race a loaded box makes wide: ffmpeg has written the truncated
    // segment and #EXT-X-ENDLIST and is on its way out, the supervisor
    // has not acted yet. The stub is held exactly there. A client reading
    // the playlist now must not be told the film is over.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("sessions")).unwrap();
    let hold = tmp.path().join("sessions").join("hold");
    std::fs::write(&hold, b"").unwrap();
    let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    wait_for(|| {
        std::fs::read_to_string(dir.join("index.m3u8")).is_ok_and(|t| t.contains("#EXT-X-ENDLIST"))
    })
    .await;
    let served = String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
    assert!(served.contains("seg_00001.ts"), "{served}");
    assert!(!served.contains("seg_00002.ts"), "{served}");
    assert!(!served.contains("seg_00003.ts"), "{served}");
    assert!(!served.contains("#EXT-X-ENDLIST"), "{served}");
    // Released: the child dies, the session is repaired and goes on. Still
    // no end marker, and the damaged tail is gone.
    std::fs::remove_file(&hold).unwrap();
    wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
    let served = String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
    assert!(!served.contains("#EXT-X-ENDLIST"), "{served}");
    assert!(!served.contains("seg_00003.ts"), "{served}");
    mgr.stop(&id).await;
    assert!(mgr.media_playlist(&id).await.is_none());
}

/// Stub ffmpeg on a scratch disk that is full while `<tmp>/full` exists.
/// Then it does `when_full` (shell; `$d` is the session dir, `$last` the
/// playlist), which ends the way the real one does: silently. With room it
/// writes one good segment more, records its argv in `args2.txt` and stays.
fn write_full_disk_stub(tmp: &std::path::Path, when_full: &str) -> PathBuf {
    let path = tmp.join("ffmpeg_full_disk_stub.sh");
    let script = format!(
        "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             [ \"$last\" = - ] && exit 1\n\
             case \"$last\" in */index.m3u8) ;; *) exit 0;; esac\n\
             d=$(dirname \"$last\")\n\
             if [ -e '{}/full' ]; then\n{when_full}\nfi\n\
             n=0; while [ -e \"$d/seg_0000$n.ts\" ]; do n=$((n+1)); done\n\
             printf 'seg' > \"$d/seg_0000$n.ts\"\n\
             printf '#EXTINF:2.000000,\\nseg_0000%s.ts\\n' $n >> \"$last\"\n\
             {{ printf '%s\\n' \"$@\"; echo {ARGV_END}; }} > \"$d/args2.txt\"\n\
             exec sleep 30\n",
        tmp.display()
    );
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(script.as_bytes()).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    std::fs::write(tmp.join("full"), "").unwrap();
    path
}

fn x264_plan() -> TranscodePlan {
    let mut plan = remux_plan();
    if let TranscodePlan::Transcode { video, .. } = &mut plan {
        *video = crate::plan::VideoOp::EncodeH264 {
            scale_to_height: None,
            tone_map: false,
            burn_subtitle_index: None,
            source_height: None,
        };
    }
    plan
}

/// Two listed segments, neither with a byte in it; ffmpeg runs on.
const NOTHING_WRITTEN: &str = ": > \"$d/seg_00000.ts\"; : > \"$d/seg_00001.ts\"\n\
        printf '#EXTM3U\\n#EXTINF:2.000000,\\nseg_00000.ts\\n#EXTINF:2.000000,\\nseg_00001.ts\\n' > \"$last\"\n\
        exec sleep 30";

/// Two whole segments, the one the disk ran out in, an empty one, and a
/// clean end of the title.
const FULL_MIDWAY: &str = "for i in 0 1 2; do printf 'seg' > \"$d/seg_0000$i.ts\"; done\n\
        : > \"$d/seg_00003.ts\"\n\
        printf '#EXTM3U\\n' > \"$last\"\n\
        for i in 0 1 2 3; do printf '#EXTINF:2.000000,\\nseg_0000%s.ts\\n' $i >> \"$last\"; done\n\
        echo '#EXT-X-ENDLIST' >> \"$last\"\n\
        exit 0";

/// A manager whose disk has room once `<tmp>/full` is gone, and how often
/// it was asked: every count is one look by a session waiting for room.
fn full_disk_manager(
    tmp: &tempfile::TempDir,
    ffmpeg: PathBuf,
    give_up_after: Duration,
) -> (SessionManager, Arc<AtomicU64>) {
    let mut mgr = manager_with_stub(tmp, ffmpeg);
    let looks = Arc::new(AtomicU64::new(0));
    mgr.scratch = Scratch {
        has_room: Arc::new({
            let (looks, full) = (looks.clone(), tmp.path().join("full"));
            move |_| {
                looks.fetch_add(1, Ordering::SeqCst);
                !full.exists()
            }
        }),
        check_every: Duration::from_millis(20),
        give_up_after,
    };
    (mgr, looks)
}

const NEVER: Duration = Duration::from_secs(3600);

/// Simulator seeds 121 and 175: another session filled the scratch disk,
/// ffmpeg wrote empty segments without a word, and the session answered
/// 200 for as long as the client asked.
#[tokio::test]
async fn a_session_on_a_full_scratch_disk_is_not_ready_and_plays_once_there_is_room() {
    let tmp = tempfile::tempdir().unwrap();
    let stub = write_full_disk_stub(tmp.path(), NOTHING_WRITTEN);
    let (mgr, looks) = full_disk_manager(&tmp, stub, NEVER);
    let resumed = StartOpts {
        plan: x264_plan(),
        start_secs: 6,
        ..opts("/lib/a.mkv")
    };
    let id = mgr.start(resumed).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    wait_for(|| looks.load(Ordering::SeqCst) > 0).await;
    // "Not ready", not a 200 over empty files.
    assert!(mgr.media_playlist(&id).await.unwrap().is_err());
    assert!(!mgr.segment_exists(&id, "seg_00000.ts").await);

    std::fs::remove_file(tmp.path().join("full")).unwrap();
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
    // From where it was to start.
    assert_eq!(arg_after(&args, "-ss"), Some("6"));
    assert_eq!(arg_after(&args, "-start_number"), Some("3"));
    let served = String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
    assert!(served.contains("seg_00000.ts"), "{served}");
    assert!(mgr.segment_exists(&id, "seg_00000.ts").await);
    mgr.stop(&id).await;
}

#[tokio::test]
async fn a_disk_that_fills_midway_keeps_what_was_written_and_goes_on_from_there() {
    let tmp = tempfile::tempdir().unwrap();
    let stub = write_full_disk_stub(tmp.path(), FULL_MIDWAY);
    let (mgr, looks) = full_disk_manager(&tmp, stub, NEVER);
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    wait_for(|| looks.load(Ordering::SeqCst) > 0).await;
    // The clean exit is not the end of the film, and the segment the disk
    // ran out in is not whole.
    let served = String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
    assert!(served.contains("seg_00001.ts"), "{served}");
    assert!(!served.contains("seg_00002.ts"), "{served}");
    assert!(!mgr.sessions.lock().await[&id].finished);
    assert!(!dir.join("seg_00002.ts").exists() && !dir.join("seg_00003.ts").exists());

    std::fs::remove_file(tmp.path().join("full")).unwrap();
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
    // The 4 s kept, and a hair to land on the keyframe there.
    assert_eq!(arg_after(&args, "-ss"), Some("4.049"));
    mgr.stop(&id).await;
}

#[tokio::test]
async fn a_disk_that_stays_full_ends_a_session_only_when_its_client_has_nothing_left() {
    let gone =
        |mgr: &SessionManager, id: &str| mgr.sessions.try_lock().is_ok_and(|s| !s.contains_key(id));
    let tmp = tempfile::tempdir().unwrap();
    let stub = write_full_disk_stub(tmp.path(), NOTHING_WRITTEN);
    let (mgr, _) = full_disk_manager(&tmp, stub, Duration::ZERO);
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    wait_for(|| gone(&mgr, &id)).await;

    let tmp = tempfile::tempdir().unwrap();
    let stub = write_full_disk_stub(tmp.path(), FULL_MIDWAY);
    let (mgr, looks) = full_disk_manager(&tmp, stub, Duration::ZERO);
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    mgr.note_segment_served(&id, "seg_00000.ts").await;
    wait_for(|| looks.load(Ordering::SeqCst) > 5).await;
    assert!(!gone(&mgr, &id), "one segment is still to be played");
    mgr.note_segment_served(&id, "seg_00001.ts").await;
    wait_for(|| gone(&mgr, &id)).await;
}

#[tokio::test]
async fn an_emptied_playlist_is_restored_from_the_last_good_one() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let good = "#EXTM3U\n#EXTINF:2.0,\nseg_00000.ts\n#EXTINF:2.0,\nseg_00001.ts\n";
    std::fs::write(dir.join("index.m3u8"), good).unwrap();
    std::fs::write(dir.join("seg_00000.ts"), "seg").unwrap();
    std::fs::write(dir.join("seg_00001.ts"), "seg").unwrap();
    let mut watch = OutputWatch::default();
    assert!(!watch.write_failed(dir, false).await);
    std::fs::write(dir.join("index.m3u8"), "").unwrap();
    // ffmpeg may be about to fill the one it has just opened.
    std::fs::write(dir.join("seg_00002.ts"), "").unwrap();
    assert!(!watch.write_failed(dir, false).await);
    assert!(watch.write_failed(dir, true).await);
    std::fs::write(dir.join("seg_00003.ts"), "").unwrap();
    assert!(watch.write_failed(dir, false).await);
    assert_eq!(watch.playlist, good);
    // A refused start lists an empty segment of no length: not this.
    std::fs::write(dir.join("index.m3u8"), "#EXTINF:0.000000,\nseg_00002.ts\n").unwrap();
    assert!(!OutputWatch::default().write_failed(dir, true).await);
}

/// The cause of F5 with the real ffmpeg: no write of it succeeds (a file
/// size limit of 0 stands in for the full disk), it says nothing and exits
/// 0. The session must notice, and play once writes work again.
#[cfg(feature = "requires-ffmpeg")]
#[tokio::test]
async fn real_ffmpeg_on_a_full_disk_is_noticed_and_the_title_plays_afterwards() {
    let Some(ffmpeg) = real_ffmpeg() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("clip.mkv");
    make_clip(&ffmpeg, 8, &["-c:a", "aac", src.to_str().unwrap()]);
    let full = tmp.path().join("full");
    std::fs::write(&full, "").unwrap();
    let wrapper = tmp.path().join("limited_ffmpeg.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ntrap '' XFSZ\n[ -e '{}' ] && ulimit -f 0\nexec '{ffmpeg}' \"$@\"\n",
            full.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (mgr, looks) = full_disk_manager(&tmp, wrapper, NEVER);
    let id = mgr
        .start(h264_remux_opts(src.to_str().unwrap()))
        .await
        .unwrap();
    wait_for(|| looks.load(Ordering::SeqCst) > 0).await;
    assert!(mgr.media_playlist(&id).await.unwrap().is_err());

    std::fs::remove_file(&full).unwrap();
    let dir = session_dir(&mgr, &id).await;
    wait_for(|| {
        std::fs::read_to_string(dir.join("index.m3u8")).is_ok_and(|t| t.contains("#EXT-X-ENDLIST"))
    })
    .await;
    assert!(!packet_times(&ffmpeg, &dir.join("seg_00000.ts"), "v:0").is_empty());
    mgr.stop(&id).await;
}

#[tokio::test]
async fn a_finished_titles_endlist_is_served() {
    // A clean exit is the end of the film: the marker goes out.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_damage_stub_as(tmp.path(), "true", 0));
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    for _ in 0..1000 {
        if let Some(Ok(bytes)) = mgr.media_playlist(&id).await
            && String::from_utf8_lossy(&bytes).contains("#EXT-X-ENDLIST")
        {
            mgr.stop(&id).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("a cleanly finished title never served #EXT-X-ENDLIST");
}

#[tokio::test]
async fn damage_repair_without_the_copy_start_falls_back_to_the_asked_second() {
    // The stub answers the "where did the copy begin" read with nothing
    // (as a failed or timed-out ffmpeg would): the repair still happens,
    // counted from the second the copy was asked for (10 + the 4 s kept).
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
    let opts = StartOpts {
        start_secs: 10,
        ..h264_remux_opts("/lib/a.mkv")
    };
    let id = mgr.start(opts).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
        .await
        .join("\n");
    assert!(args.contains("-ss\n14\n"), "{args}");
    assert!(args.contains("-c:v\nh264_videotoolbox\n"), "{args}");
    mgr.stop(&id).await;
}

#[tokio::test]
async fn damage_repair_keeps_every_segment_a_client_already_fetched() {
    let tmp = tempfile::tempdir().unwrap();
    // Hold the stub after it listed its segments, so the "client" can
    // fetch segment 2 before the child dies.
    std::fs::create_dir_all(tmp.path().join("sessions")).unwrap();
    let hold = tmp.path().join("sessions").join("hold");
    std::fs::write(&hold, b"").unwrap();
    let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    wait_for(|| dir.join("index.m3u8").exists()).await;
    mgr.note_segment_served(&id, "seg_00002.ts").await;
    mgr.note_segment_served(&id, "audio_1_00009.ts").await; // not a main segment
    std::fs::remove_file(&hold).unwrap();
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
        .await
        .join("\n");
    assert!(args.contains("-ss\n6\n"), "{args}");
    let playlist = std::fs::read_to_string(dir.join("index.m3u8")).unwrap();
    assert!(playlist.ends_with("seg_00002.ts\n"), "{playlist}");
    assert!(dir.join("seg_00002.ts").exists(), "a fetched segment stays");
    assert!(!dir.join("seg_00003.ts").exists());
    mgr.stop(&id).await;
}

/// Start a copy session on a stub whose first child dies as `on_death`
/// / `exit` say, wait for the respawned child, and return its argv plus
/// whether the session was switched to the repair.
async fn respawn_after(on_death: &str, exit: i32) -> (String, bool) {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_damage_stub_as(tmp.path(), on_death, exit));
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    // The second child stays up, so the session is there to look at: no
    // sleep, and no race with the restart cap tearing it down.
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
        .await
        .join("\n");
    let guard = mgr.sessions.lock().await;
    let s = guard.get(&id).expect("session is still running");
    let repaired = s.tolerant;
    assert_eq!(repaired, s._permit.as_ref().unwrap().is_cpu());
    assert_eq!(repaired, audio_op_of(&s.plan) != AudioOp::Copy);
    drop(guard);
    mgr.stop(&id).await;
    (args, repaired)
}

#[tokio::test]
async fn a_crash_that_is_not_damage_keeps_the_plain_copy() {
    // An ordinary death (exit 1, an unrelated last word): the respawn
    // carries the healthy argv, still a pure stream copy on a copy slot.
    for on_death in ["true", "echo 'Conversion failed!' >&2"] {
        let (args, repaired) = respawn_after(on_death, 1).await;
        assert!(!repaired, "{on_death}");
        assert!(args.contains("-c:v\ncopy\n-c:a\ncopy\n"), "{args}");
    }
}

#[tokio::test]
async fn an_old_damage_warning_does_not_make_a_later_crash_damage() {
    // The damage words early in a child's output, then plenty of other
    // lines, then an unrelated death: not damage. Only the lines a child
    // closes with count.
    let on_death = "echo '[matroska @ 0x1] Invalid data found when processing input' >&2\n\
            for i in 1 2 3 4 5 6 7 8 9 10 11 12; do echo \"frame= $i fps=0\" >&2; done\n\
            echo 'No space left on device' >&2";
    let (args, repaired) = respawn_after(on_death, 1).await;
    assert!(!repaired);
    assert!(args.contains("-c:v\ncopy\n-c:a\ncopy\n"), "{args}");
    // The same words as the child's last lines are damage.
    let on_death = "for i in 1 2 3 4 5 6 7 8 9 10 11 12; do echo \"frame= $i fps=0\" >&2; done\n\
            echo 'av_interleaved_write_frame(): Invalid data found when processing input' >&2\n\
            echo 'Conversion failed!' >&2";
    let (args, repaired) = respawn_after(on_death, 1).await;
    assert!(repaired);
    assert!(!args.contains("-c:v\ncopy"), "{args}");
}

#[test]
fn stderr_tail_counts_only_closing_damage_lines() {
    let fatal = "av_interleaved_write_frame(): Invalid data found when processing input";
    let tail = StderrTail::default();
    assert!(!tail.died_of_damage(), "nothing printed");
    tail.note("[hls @ 0x1] Non-monotonic DTS in output stream 0:0");
    assert!(!tail.died_of_damage());
    tail.note(fatal);
    tail.note("Conversion failed!");
    assert!(tail.died_of_damage(), "the run's closing lines");
    // The same line followed by a screenful of others is history.
    for _ in 0..DAMAGE_TAIL_LINES {
        tail.note("frame= 1 fps=0");
    }
    assert!(!tail.died_of_damage());
    // A fresh child starts clean whatever the last one said.
    assert!(!StderrTail::default().died_of_damage());
}

fn audio_op_of(plan: &TranscodePlan) -> AudioOp {
    match plan {
        TranscodePlan::Transcode { audio, .. } => audio.clone(),
        other => panic!("expected transcode, got {other:?}"),
    }
}

#[test]
fn odd_picture_size_is_read_from_the_probe_line() {
    assert!(is_odd_picture_size(b"853,479\n"));
    assert!(is_odd_picture_size(b"853,480\n"));
    assert!(is_odd_picture_size(b"1920,1079\n"));
    // MPEG-TS lists the stream under its program too.
    assert!(is_odd_picture_size(b"\n853,479\n853,479\n"));
    assert!(!is_odd_picture_size(b"1920,1080\n"));
    assert!(!is_odd_picture_size(b"958,402\n"));
    // Unknown is never "odd": the argv must stay as it was.
    for junk in [&b""[..], b"N/A,N/A\n", b"0,0\n", b"853\n", b"not a size"] {
        assert!(!is_odd_picture_size(junk));
    }
}

#[test]
fn segment_index_parses_only_segment_names() {
    assert_eq!(segment_index("seg_00000.ts"), Some(0));
    assert_eq!(segment_index("seg_00042.ts"), Some(42));
    assert_eq!(segment_index("seg_123456.ts"), Some(123456));
    assert_eq!(segment_index("index.m3u8"), None);
    assert_eq!(segment_index("args.txt"), None);
    assert_eq!(segment_index("seg_.ts"), None);
    assert_eq!(segment_index("seg_abc.ts"), None);
}

fn audio_track(lang: Option<&str>, title: Option<&str>) -> AudioTrack {
    AudioTrack {
        index: 1,
        codec: Some("aac".into()),
        channels: Some(2),
        language: lang.map(str::to_string),
        title: title.map(str::to_string),
    }
}

#[test]
fn rendition_name_prefers_language_then_title_then_position() {
    // Language wins, and doubles as the display NAME (like the subs tag).
    let r = rendition_from(
        Some(&audio_track(Some("spa"), Some("Commentary"))),
        1,
        false,
        Some(1),
    );
    assert_eq!(r.name, "spa");
    assert_eq!(r.language.as_deref(), Some("spa"));
    assert_eq!(r.uri.as_deref(), Some("audio_1.m3u8"));
    assert!(!r.is_default);

    // No language ⇒ fall back to the track title; LANGUAGE is then omitted.
    let r = rendition_from(
        Some(&audio_track(None, Some("Director"))),
        2,
        false,
        Some(2),
    );
    assert_eq!(r.name, "Director");
    assert!(r.language.is_none());
    assert_eq!(r.uri.as_deref(), Some("audio_2.m3u8"));

    // Neither ⇒ a positional NAME (never empty — NAME is required).
    let r = rendition_from(Some(&audio_track(None, None)), 3, false, Some(3));
    assert_eq!(r.name, "Audio 4");

    // The in-band primary: DEFAULT, no URI, no track metadata.
    let r = rendition_from(None, 0, true, None);
    assert_eq!(r.name, "Audio 1");
    assert!(r.is_default);
    assert!(r.uri.is_none());
}

#[test]
fn blank_language_falls_through_to_title() {
    // A whitespace-only tag must not become an empty NAME/LANGUAGE.
    let r = rendition_from(
        Some(&audio_track(Some("  "), Some("Extra"))),
        1,
        false,
        Some(1),
    );
    assert_eq!(r.name, "Extra");
    assert!(r.language.is_none());
}

#[test]
fn alt_audio_advertisable_on_vod_grid_and_preencoded_only() {
    // Non-live sessions on the VOD grid (fresh or resumed, since resumed
    // children preserve title timestamps via `-output_ts_offset`) and
    // pre-encoded entries advertise native alternate-audio renditions.
    assert!(
        alt_audio_advertisable(true, false, "movie"),
        "on-grid VOD session (fresh or resumed) must advertise alt-audio"
    );
    assert!(
        alt_audio_advertisable(true, false, "episode"),
        "on-grid episode session must advertise alt-audio"
    );
    assert!(
        alt_audio_advertisable(false, true, "movie"),
        "pre-encoded entry must advertise alt-audio"
    );
    assert!(
        !alt_audio_advertisable(false, false, "movie"),
        "off-grid copy-remux without keyframe cache has no master and must suppress"
    );
    assert!(
        !alt_audio_advertisable(true, false, "live"),
        "live streams must never advertise VOD alt-audio renditions"
    );
}

#[test]
fn dedupe_rendition_names_disambiguates_same_language_tracks() {
    // The common dual-eng layout: an English main track + an English
    // commentary. rendition_from names both "eng" (language wins), so the
    // group would emit two NAME="eng" lines — an RFC 8216 §4.3.4.1.1 MUST
    // violation. The dedupe pass must make every NAME pairwise-distinct.
    let mut group = vec![
        rendition_from(Some(&audio_track(Some("eng"), None)), 0, true, None),
        rendition_from(
            Some(&audio_track(Some("eng"), Some("Commentary"))),
            1,
            false,
            Some(1),
        ),
    ];
    dedupe_rendition_names(&mut group);
    let names: Vec<&str> = group.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["eng", "eng (2)"], "names must be distinct");

    // A triple collision (plus a candidate that itself pre-exists) still
    // converges to pairwise-distinct names with no accidental re-collision.
    let mut trip = vec![
        rendition_from(Some(&audio_track(Some("eng"), None)), 0, true, None),
        rendition_from(Some(&audio_track(Some("eng"), None)), 1, false, Some(1)),
        rendition_from(Some(&audio_track(Some("eng"), None)), 2, false, Some(2)),
    ];
    dedupe_rendition_names(&mut trip);
    let uniq: std::collections::HashSet<&str> = trip.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(uniq.len(), 3, "all three NAMEs must be distinct: {trip:?}");

    // Distinct languages are left untouched.
    let mut mixed = vec![
        rendition_from(Some(&audio_track(Some("eng"), None)), 0, true, None),
        rendition_from(Some(&audio_track(Some("spa"), None)), 1, false, Some(1)),
    ];
    dedupe_rendition_names(&mut mixed);
    assert_eq!(mixed[0].name, "eng");
    assert_eq!(mixed[1].name, "spa");
}

#[test]
fn audio_rendition_assets_are_recognized() {
    assert!(is_audio_rendition_asset("audio_1.m3u8"));
    assert!(is_audio_rendition_asset("audio_2_00000.ts"));
    // Not a rendition asset: the video variant, subs, iframe, arbitrary names.
    assert!(!is_audio_rendition_asset("media.m3u8"));
    assert!(!is_audio_rendition_asset("seg_00000.ts"));
    assert!(!is_audio_rendition_asset("subs.m3u8"));
    assert!(!is_audio_rendition_asset("audio_1.txt"));
}

#[test]
fn restart_budget_resets_after_sustained_healthy_run() {
    // Regression: MAX_RESTARTS was session-lifetime — three transient
    // hiccups spread across a two-hour movie tore the session down exactly
    // like a tight crash-loop. A child that ran >= HEALTHY_RUN_RESET
    // resets the budget; short-lived children keep accumulating.
    let healthy = HEALTHY_RUN_RESET;
    let almost = HEALTHY_RUN_RESET - Duration::from_secs(1);
    // At the cap, but the dead child ran healthily → budget resets to 0.
    assert_eq!(effective_restart_count(MAX_RESTARTS, healthy), 0);
    assert_eq!(
        effective_restart_count(MAX_RESTARTS, healthy + Duration::from_secs(3600)),
        0
    );
    // A short-lived child keeps the accumulated count (crash-loop).
    assert_eq!(effective_restart_count(2, almost), 2);
    assert_eq!(
        effective_restart_count(MAX_RESTARTS, Duration::ZERO),
        MAX_RESTARTS
    );
    // A failed respawn reports ZERO run time and must never reset —
    // otherwise a permanently-broken respawn retries forever.
    assert_eq!(effective_restart_count(1, Duration::ZERO), 1);
    // Fresh sessions are unaffected.
    assert_eq!(effective_restart_count(0, almost), 0);
}

#[test]
fn crash_resume_math() {
    // Derive from the segment-length constant so a perf bump to
    // HLS_SEGMENT_SECS can't silently rot these literals (it did once).
    let secs = u64::from(crate::args::HLS_SEGMENT_SECS);
    // 2 segments (idx 0,1) written from a fresh start → resume at 2×seglen.
    assert_eq!(crash_resume_secs(0, 0, 2), 2 * secs);
    // Compounds from the crashed child's own spawn offset + numbering.
    assert_eq!(crash_resume_secs(100, 5, 10), 100 + 5 * secs);
    // No segments written → stay at the spawn offset.
    assert_eq!(crash_resume_secs(50, 3, 3), 50);
    // Defensive: never rewind even on an impossible numbering regression.
    assert_eq!(crash_resume_secs(50, 3, 2), 50);
}

#[tokio::test]
async fn max_segment_index_finds_furthest_segment() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();
    assert_eq!(max_segment_index(&dir).await, None, "no segments yet");
    for name in ["seg_00003.ts", "seg_00007.ts", "index.m3u8", "args.txt"] {
        std::fs::write(dir.join(name), b"x").unwrap();
    }
    assert_eq!(max_segment_index(&dir).await, Some(7));
    // Unreadable/missing dir → None, not a panic.
    assert_eq!(max_segment_index(&tmp.path().join("nope")).await, None);
}

/// A stub that CRASHES on its first invocation after writing two segments
/// (simulating an encode that died ~8s in), then behaves like a healthy
/// long-running ffmpeg on every later invocation, recording its argv.
fn write_crash_once_stub(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("ffmpeg_crash_once.sh");
    let flag = dir.join("crashed.flag");
    let mut f = std::fs::File::create(&path).unwrap();
    let script = format!(
        "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             [ \"$last\" = - ] && exit 1\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             if [ ! -f \"{flag}\" ]; then\n\
               : > \"{flag}\"\n\
               printf 'seg' > \"$d/seg_00000.ts\"\n\
               printf 'seg' > \"$d/seg_00001.ts\"\n\
               printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_00000.ts\\n#EXTINF:2.0,\\nseg_00001.ts\\n' > \"$last\"\n\
               exit 1\n\
             fi\n\
             {{ printf '%s\\n' \"$@\"; echo {ARGV_END}; }} > \"$d/args.txt\"\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             sleep 30\n",
        flag = flag.display()
    );
    f.write_all(script.as_bytes()).unwrap();
    // Close the fd before chmod/exec to avoid an ETXTBSY race on exec.
    f.sync_all().unwrap();
    drop(f);
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

/// Last line the stubs write into args.txt. `> args.txt` truncates before
/// the shell flushes the argv, so a poll could read `-start_number` without
/// its value; only an argv ending in this marker is complete. A builtin
/// `echo`, not a write-then-`mv`: a forked `mv` outlives the pid-only kill
/// and races the session-dir removal.
const ARGV_END: &str = "--argv-end--";

/// Poll the respawned child's recorded argv until it is complete and
/// `pred` matches. Same 10s ceiling as [`wait_for`].
async fn wait_for_args<F>(path: &std::path::Path, mut pred: F) -> Vec<String>
where
    F: FnMut(&[String]) -> bool,
{
    for _ in 0..1000 {
        if let Ok(text) = std::fs::read_to_string(path) {
            let mut args: Vec<String> = text.lines().map(str::to_string).collect();
            if args.last().map(String::as_str) == Some(ARGV_END) {
                args.pop();
                if pred(&args) {
                    return args;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("expected argv never appeared at {}", path.display());
}

/// A stub that dies the way ffmpeg does on a Matroska file with timestamps
/// before zero: an empty first segment, listed with a zero duration, the
/// "Invalid data" line a damaged packet also gets, and exit 1 (ffmpeg 5.1;
/// 6.1 exits 183). It dies like that `deaths` times; every later run
/// records its argv and stays up.
fn write_dies_on_first_packets_stub(dir: &std::path::Path, deaths: u32) -> PathBuf {
    let path = dir.join("ffmpeg_untimed.sh");
    let flag = dir.join("died.count");
    let mut f = std::fs::File::create(&path).unwrap();
    let script = format!(
        "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             n=$(cat \"{flag}\" 2>/dev/null || echo 0)\n\
             if [ \"$n\" -lt {deaths} ]; then\n\
               echo $((n + 1)) > \"{flag}\"\n\
               : > \"$d/seg_00000.ts\"\n\
               printf '#EXTM3U\\n#EXT-X-DISCONTINUITY\\n#EXTINF:0.000000,\\nseg_00000.ts\\n#EXT-X-ENDLIST\\n' > \"$last\"\n\
               while [ -f \"$d/../hold\" ]; do sleep 0.02; done\n\
               echo 'av_interleaved_write_frame(): Invalid data found when processing input' >&2\n\
               exit 1\n\
             fi\n\
             {{ printf '%s\\n' \"$@\"; echo {ARGV_END}; }} > \"$d/args.txt\"\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             sleep 30\n",
        flag = flag.display()
    );
    f.write_all(script.as_bytes()).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

#[tokio::test]
async fn only_a_playlist_of_empty_segments_reads_as_a_refused_start() {
    let tmp = tempfile::tempdir().unwrap();
    let m = tmp.path().join("index.m3u8");
    assert!(!listed_only_empty_segments(&m).await, "no playlist");
    std::fs::write(&m, "#EXTM3U\n#EXT-X-VERSION:3\n").unwrap();
    assert!(!listed_only_empty_segments(&m).await, "nothing listed");
    std::fs::write(&m, "#EXTM3U\n#EXTINF:0.000000,\nseg_00000.ts\n").unwrap();
    assert!(listed_only_empty_segments(&m).await);
    std::fs::write(&m, "#EXTM3U\n#EXTINF:2.083333,\nseg_00000.ts\n").unwrap();
    assert!(!listed_only_empty_segments(&m).await, "media was written");
}

// Rig finding 5 (t-negative-audio-start-mkv): ffmpeg exited on the first
// packets, the empty segment it left was counted as 2 s of progress, and
// the respawn went to `-ss 2` behind a discontinuity: the first 2 s of the
// title were never played.
#[tokio::test]
async fn a_copy_that_dies_before_any_media_starts_over_with_timestamps_filled_in() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_dies_on_first_packets_stub(tmp.path(), 1));
    let id = mgr.start(opts("/lib/negative.mkv")).await.unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let dir = dir.parent().unwrap().to_path_buf();
    let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
    let bsf = args.iter().position(|s| s == "-bsf:v").expect("-bsf:v");
    assert_eq!(args[bsf + 1], crate::args::FILL_MISSING_VIDEO_TS);
    // The refusal reads like damage ("Invalid data"), but nothing was
    // written: the retry comes first and the title stays a stream copy,
    // off the CPU cap.
    assert_eq!(arg_after(&args, "-c:v"), Some("copy"), "{args:?}");
    assert_eq!(arg_after(&args, "-c:a"), Some("copy"), "{args:?}");
    assert!(!mgr.sessions.lock().await[&id].tolerant);
    assert_eq!(mgr.limiter.active(), (1, 0));
    assert!(!args.iter().any(|s| s == "-ss"), "from the start: {args:?}");
    assert!(
        !args.iter().any(|s| s == "-start_number"),
        "nothing was written, so numbering starts over: {args:?}"
    );
    {
        let sessions = mgr.sessions.lock().await;
        let s = &sessions[&id];
        assert_eq!((s.start_secs, s.start_number), (0, 0));
        assert!(s.crash_junctions.is_empty(), "there is no seam to mark");
    }
    // The session keeps the setting: a seek respawns the same way.
    std::fs::remove_file(dir.join("args.txt")).unwrap();
    assert!(mgr.seek(&id, 120).await);
    let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
    assert!(args.iter().any(|s| s == "-bsf:v"), "{args:?}");
    mgr.stop(&id).await;
}

// The refused first attempt leaves a playlist that ends in ffmpeg's own
// #EXT-X-ENDLIST. A client must never be served it: not while that child
// is dying, and not once the retry is up.
#[tokio::test]
async fn a_refused_starts_endlist_is_never_served() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("sessions")).unwrap();
    let hold = tmp.path().join("sessions").join("hold");
    std::fs::write(&hold, b"").unwrap();
    let mgr = manager_with_stub(&tmp, write_dies_on_first_packets_stub(tmp.path(), 1));
    let id = mgr.start(opts("/lib/negative.mkv")).await.unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let dir = dir.parent().unwrap().to_path_buf();
    wait_for(|| {
        std::fs::read_to_string(dir.join("index.m3u8")).is_ok_and(|t| t.contains("#EXT-X-ENDLIST"))
    })
    .await;
    // The only entry is empty and may be replaced. Signal "not ready"
    // until the retry supplies real bytes, as on initial startup.
    let pending = mgr.media_playlist(&id).await.unwrap().unwrap_err();
    assert_eq!(pending.kind(), std::io::ErrorKind::WouldBlock);
    std::fs::remove_file(&hold).unwrap();
    wait_for_args(&dir.join("args.txt"), |_| true).await;
    // The retry's own playlist, not the dead attempt's.
    wait_for(|| dir.join("index.m3u8").exists()).await;
    let served = String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
    assert!(!served.contains("#EXT-X-ENDLIST"), "{served}");
    assert!(!served.contains("#EXTINF:0.000000"), "{served}");
    mgr.stop(&id).await;
}

// The order of the two recoveries, from the other side: damage met after
// media was written is the repair's (decode and re-encode from the damaged
// segment), never the timestamp retry.
#[tokio::test]
async fn damage_after_media_was_written_takes_the_repair_not_the_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
    let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
    let dir = session_dir(&mgr, &id).await;
    let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
    assert!(!args.iter().any(|s| s == "-bsf:v"), "{args:?}");
    assert_ne!(arg_after(&args, "-c:v"), Some("copy"), "{args:?}");
    {
        let sessions = mgr.sessions.lock().await;
        assert!(sessions[&id].tolerant);
        assert!(!sessions[&id].fill_missing_ts);
    }
    mgr.stop(&id).await;
}

// And when the retry is refused too, the repair takes over: the title is
// re-encoded from its start rather than given up on.
#[tokio::test]
async fn a_start_refused_twice_falls_through_to_the_repair() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_dies_on_first_packets_stub(tmp.path(), 2));
    let id = mgr.start(opts("/lib/negative.mkv")).await.unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
    assert_ne!(arg_after(&args, "-c:v"), Some("copy"), "{args:?}");
    assert!(!args.iter().any(|s| s == "-bsf:v"), "{args:?}");
    assert!(!args.iter().any(|s| s == "-ss"), "from the start: {args:?}");
    assert!(mgr.sessions.lock().await[&id].tolerant);
    mgr.stop(&id).await;
}

#[tokio::test]
async fn a_crash_after_media_was_written_resumes_without_touching_timestamps() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_crash_once_stub(tmp.path()));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
    assert!(!args.iter().any(|s| s == "-bsf:v"), "{args:?}");
    assert!(args.iter().any(|s| s == "-ss"), "{args:?}");
    mgr.stop(&id).await;
}

#[cfg(feature = "requires-ffmpeg")]
fn runnable_ffmpeg() -> Option<String> {
    let bin = std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".into());
    let runs = std::process::Command::new(&bin)
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !runs {
        eprintln!("SKIP: {bin} is not runnable");
    }
    runs.then_some(bin)
}

// The same, against real media: H.264 and AAC in Matroska, every timestamp
// moved 1 s before zero. The title is 8 s; main played 6 of them.
#[cfg(feature = "requires-ffmpeg")]
#[tokio::test]
async fn real_ffmpeg_matroska_with_timestamps_before_zero_plays_from_its_first_frame() {
    let Some(ffmpeg) = runnable_ffmpeg() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("negative.mkv");
    let made = std::process::Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=24:duration=8",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=8"])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .args([
            "-bf",
            "2",
            "-g",
            "48",
            "-keyint_min",
            "48",
            "-sc_threshold",
            "0",
        ])
        .args(["-c:a", "aac", "-output_ts_offset", "-1"])
        .args(["-avoid_negative_ts", "disabled"])
        .arg(&src)
        .status()
        .expect("spawn ffmpeg to build the fixture");
    assert!(made.success(), "ffmpeg failed to build the fixture");

    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 4,
        }),
        ffmpeg.clone(),
        tmp.path().join("sessions"),
        HwEncoder::Cpu,
    );
    let id = mgr.start(opts(src.to_str().unwrap())).await.unwrap();
    let manifest = mgr.manifest_path(&id).await.unwrap();
    // The first ffmpeg leaves an ENDLIST too; wait for the one with media.
    wait_for(|| {
        std::fs::read_to_string(&manifest)
            .is_ok_and(|m| m.contains("#EXT-X-ENDLIST") && m.contains("seg_00003.ts"))
    })
    .await;
    // Recovered as a stream copy, not by the damage repair's re-encode.
    {
        let sessions = mgr.sessions.lock().await;
        assert!(sessions[&id].fill_missing_ts && !sessions[&id].tolerant);
    }
    let playlist = std::fs::read_to_string(&manifest).unwrap();
    let listed: Vec<&str> = playlist.lines().filter(|l| l.starts_with("seg_")).collect();
    assert_eq!(
        listed,
        [
            "seg_00000.ts",
            "seg_00001.ts",
            "seg_00002.ts",
            "seg_00003.ts"
        ],
        "{playlist}"
    );
    let secs: f64 = playlist
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .filter_map(|v| v.trim_end_matches(',').parse::<f64>().ok())
        .sum();
    assert!(
        (7.9..=8.3).contains(&secs),
        "the whole 8 s title: {playlist}"
    );
    // All 192 frames, the 24 before zero included.
    let ffprobe = std::env::var("TRANSCODER_FFPROBE_BIN")
        .unwrap_or_else(|_| crate::routes::ffprobe_bin(&ffmpeg));
    let frames: usize = listed
        .iter()
        .map(|seg| {
            let out = std::process::Command::new(&ffprobe)
                .args(["-v", "error", "-select_streams", "v:0"])
                .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
                .arg(manifest.parent().unwrap().join(seg))
                .output()
                .expect("ffprobe");
            // Lines that are a time: ffprobe 5.1 puts a blank line after
            // a packet that carries side data.
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| l.trim().trim_end_matches(',').parse::<f64>().is_ok())
                .count()
        })
        .sum();
    assert_eq!(frames, 192);
    mgr.stop(&id).await;
}

#[tokio::test]
async fn crash_respawn_resumes_at_furthest_position_with_monotonic_numbering() {
    // Regression: a crash respawn re-used the stale grant/seek offset and
    // reset segment numbering to 0 — playback silently rewound to the
    // session start and new seg_00000.ts aliased the old one. The
    // supervisor must resume at ~the furthest-encoded position
    // (spawn offset + segments_written × seglen) and continue numbering.
    let tmp = tempfile::tempdir().unwrap();
    let stub = write_crash_once_stub(tmp.path());
    let mgr = manager_with_stub(&tmp, stub);
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let dir = dir.parent().unwrap().to_path_buf();

    // The first child wrote seg_00000+seg_00001 then crashed; the healthy
    // respawn records its argv.
    let args = wait_for_args(&dir.join("args.txt"), |a| a.iter().any(|s| s == "-ss")).await;
    let ss = args
        .iter()
        .position(|s| s == "-ss")
        .expect("crash respawn must bake a resume -ss");
    // 2 segments past offset 0, derived from the segment-length constant.
    let resume_secs = 2 * u64::from(crate::args::HLS_SEGMENT_SECS);
    assert_eq!(
        args[ss + 1],
        resume_secs.to_string(),
        "2 segments × seglen past offset 0: {args:?}"
    );
    // The respawn appends to the finished list: ffmpeg numbers from
    // -start_number (the first listed segment, 0, so omitted) plus the two
    // segments it parsed, i.e. continues at seg_00002.
    assert!(args.iter().any(|s| s.contains("append_list")), "{args:?}");
    assert!(!args.iter().any(|s| s == "-start_number"), "{args:?}");
    assert_eq!(mgr.sessions.lock().await[&id].start_number, 2);
    assert!(
        dir.join("seg_00001.ts").exists(),
        "finished segments survive the crash"
    );

    // The session reports the resumed position, not the stale offset.
    assert_eq!(mgr.list().await[0].start_secs, resume_secs);
    mgr.stop(&id).await;
}

#[tokio::test]
async fn seek_respawn_honors_target_but_keeps_numbering_monotonic() {
    // A seek must land exactly on its target (NOT the crash-resume
    // estimate), while segment numbering still advances past everything
    // already written so stale playlist entries can't alias new media.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let manifest = mgr.manifest_path(&id).await.unwrap();
    wait_for(|| manifest.exists()).await;
    let dir = manifest.parent().unwrap().to_path_buf();

    assert!(mgr.seek(&id, 120).await, "seek must succeed");
    let args = wait_for_args(&dir.join("args.txt"), |a| {
        a.iter().any(|s| s == "120") && a.iter().any(|s| s == "-start_number")
    })
    .await;
    let ss = args.iter().position(|s| s == "-ss").expect("-ss");
    assert_eq!(args[ss + 1], "120", "seek target honored exactly");
    let sn = args
        .iter()
        .position(|s| s == "-start_number")
        .expect("seek respawn must keep numbering monotonic");
    assert_eq!(args[sn + 1], "1", "first child wrote seg_00000: {args:?}");
    mgr.stop(&id).await;
}

// 2026-10-16 review item 24: a seek numbered from the last written
// segment while the native VOD manifest is indexed by absolute time, and
// nothing ever produced the segments before a resume point.
#[tokio::test]
async fn seek_lands_on_the_native_manifest_grid() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let manifest = mgr.manifest_path(&id).await.unwrap();
    wait_for(|| manifest.exists()).await;
    let dir = manifest.parent().unwrap().to_path_buf();
    assert!(mgr.seek(&id, 125).await);
    let args = wait_for_args(&dir.join("args.txt"), |a| {
        a.iter().any(|s| s == "-start_number")
    })
    .await;
    assert_eq!(
        args[args.iter().position(|s| s == "-ss").unwrap() + 1],
        "124",
        "{args:?}"
    );
    assert_eq!(
        args[args.iter().position(|s| s == "-start_number").unwrap() + 1],
        "62",
        "{args:?}"
    );
    mgr.stop(&id).await;
}

/// A manager, a source file and a copy-remux grant for it, with the
/// file's keyframe cache seeded: keyframes every 2 s over 12 s.
async fn warm_copy_title(tmp: &tempfile::TempDir) -> (SessionManager, StartOpts) {
    let mgr = manager_with_stub(tmp, write_stub(tmp.path(), "run"));
    let input = tmp.path().join("warm.mkv");
    std::fs::write(&input, b"x").unwrap();
    crate::keyframes::seed_for_test(
        &mgr.cache_root,
        &input,
        (0..6).map(|i| f64::from(i) * 2.0).collect(),
    )
    .await;
    let opts = StartOpts {
        duration_secs: Some(12),
        ..opts(input.to_str().unwrap())
    };
    (mgr, opts)
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let at = args.iter().position(|s| s == flag)?;
    args.get(at + 1).map(String::as_str)
}

// Rig finding 1 (seek-h264-mkv-at-5 and its siblings): a warm copy-remux
// resume at 5 s spawned `-ss 4 -start_number 2`, and ffmpeg copied the
// video from the keyframe at 2 s.
#[tokio::test]
async fn warm_copy_resume_starts_on_the_keyframe_its_segment_starts_on() {
    let tmp = tempfile::tempdir().unwrap();
    let (mgr, opts) = warm_copy_title(&tmp).await;
    let id = mgr
        .start(StartOpts {
            start_secs: 5,
            ..opts
        })
        .await
        .unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let dir = dir.parent().unwrap();
    let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
    assert_eq!(arg_after(&args, "-ss"), Some("3.998"), "{args:?}");
    assert_eq!(arg_after(&args, "-copypriorss"), Some("0"), "{args:?}");
    assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
    // The session still records a whole second inside that segment, which
    // is what the synthesized manifest re-derives the segment from.
    assert_eq!(mgr.list().await[0].start_secs, 4);

    // A seek onto the grid starts on its keyframe the same way.
    std::fs::remove_file(dir.join("args.txt")).unwrap();
    assert!(mgr.seek(&id, 9).await);
    let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
    assert_eq!(arg_after(&args, "-ss"), Some("7.998"), "{args:?}");
    assert_eq!(arg_after(&args, "-copypriorss"), Some("0"), "{args:?}");
    assert_eq!(arg_after(&args, "-start_number"), Some("4"), "{args:?}");
    mgr.stop(&id).await;
}

// The other languages play from a pass of their own, lined up with the
// video by timestamp. It seeked to the whole second after the keyframe the
// video starts on, which played them up to a second early.
#[tokio::test]
async fn a_resumed_sessions_other_languages_start_where_its_video_does() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let input = tmp.path().join("film.mkv");
    std::fs::write(&input, b"x").unwrap();
    crate::keyframes::seed_for_test(&mgr.cache_root, &input, vec![0.0, 4.171, 8.342]).await;
    let mut opts = StartOpts {
        start_secs: 5,
        duration_secs: Some(12),
        ..opts(input.to_str().unwrap())
    };
    if let TranscodePlan::Transcode { alt_audio, .. } = &mut opts.plan {
        alt_audio.push((1, crate::plan::AudioOp::Copy));
    }
    let id = mgr.start(opts).await.unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let dir = dir.parent().unwrap();
    let main = wait_for_args(&dir.join("args.txt"), |_| true).await;
    let audio = wait_for_args(&dir.join("audio_args.txt"), |_| true).await;
    assert_eq!(arg_after(&main, "-ss"), Some("4.169"), "{main:?}");
    assert_eq!(arg_after(&audio, "-ss"), Some("4.169"), "{audio:?}");
    mgr.stop(&id).await;
}

// A transport stream whose PTS wraps 4.7 s in: with the exact seek ffmpeg
// can copy nothing at all (see keyframes::exact_seek_trusted), so it keeps
// the seek it has on main.
#[tokio::test]
async fn a_title_stamped_before_zero_keeps_the_whole_second_seek() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let input = tmp.path().join("wrap.ts");
    std::fs::write(&input, b"x").unwrap();
    crate::keyframes::seed_for_test(
        &mgr.cache_root,
        &input,
        (0..6).map(|i| -4.717689 + f64::from(i) * 2.0).collect(),
    )
    .await;
    let id = mgr
        .start(StartOpts {
            start_secs: 11,
            duration_secs: Some(12),
            ..opts(input.to_str().unwrap())
        })
        .await
        .unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
    let ss = arg_after(&args, "-ss").expect("a resume still seeks");
    assert!(ss.parse::<u64>().is_ok(), "a whole second: {args:?}");
    assert!(!args.iter().any(|s| s == "-copypriorss"), "{args:?}");
    assert!(args.iter().any(|s| s == "-start_number"), "{args:?}");
    mgr.stop(&id).await;
}

// Rig finding 4 (seek-large-start-ts-at-5): the cached keyframes of an
// MPEG-TS whose first PTS is 86400 s were compared with the resume offset
// as they were, none was at or before 5 s, and ffmpeg got no `-ss` at all.
#[tokio::test]
async fn warm_copy_resume_of_a_title_with_a_large_first_pts_still_seeks() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let input = tmp.path().join("broadcast.ts");
    std::fs::write(&input, b"x").unwrap();
    crate::keyframes::seed_with_start_for_test(
        &mgr.cache_root,
        &input,
        (0..6).map(|i| 86400.0 + f64::from(i) * 2.0).collect(),
        86399.978667,
    )
    .await;
    let id = mgr
        .start(StartOpts {
            start_secs: 5,
            duration_secs: Some(12),
            ..opts(input.to_str().unwrap())
        })
        .await
        .unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
    // The keyframe 4.021 s into the title opens segment 2.
    assert_eq!(arg_after(&args, "-ss"), Some("4.019"), "{args:?}");
    assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
    // What a damage repair would count on from is that keyframe on the
    // title's timeline, the one `-ss` is on: 4.021 s, not 86404 s.
    let began = mgr.sessions.lock().await[&id].keyframe_secs;
    assert_eq!(began.map(|k| (k * 1000.0).round() as i64), Some(4021));
    // The native manifest is on the same timeline: 12 s from 0, six
    // segments, resuming in the third, [4.021, 6.021).
    let manifest = mgr.vod_manifest(&id).await.expect("a finite manifest");
    assert_eq!(manifest.matches("#EXTINF:").count(), 6, "{manifest}");
    assert!(
        manifest.contains("#EXT-X-START:TIME-OFFSET=5.021"),
        "{manifest}"
    );
    mgr.stop(&id).await;
}

// The same, against real media: an MPEG-TS stamped from 86400 s.
#[cfg(feature = "requires-ffmpeg")]
#[tokio::test]
async fn real_ffmpeg_warm_copy_resume_of_a_large_first_pts_ts_starts_at_the_offset() {
    let Some(ffmpeg) = real_ffmpeg() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("broadcast.ts");
    let made = std::process::Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=24:duration=8",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=8"])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .args([
            "-bf",
            "2",
            "-g",
            "48",
            "-keyint_min",
            "48",
            "-sc_threshold",
            "0",
        ])
        .args(["-c:a", "aac", "-output_ts_offset", "86400", "-f", "mpegts"])
        .arg(&src)
        .status()
        .expect("spawn ffmpeg to build the fixture");
    assert!(made.success(), "ffmpeg failed to build the fixture");

    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 4,
        }),
        ffmpeg.clone(),
        tmp.path().join("sessions"),
        HwEncoder::Cpu,
    );
    let kf = crate::keyframes::ensure(&mgr.cache_root, &ffmpeg, &src)
        .await
        .expect("keyframe probe");
    assert_eq!(kf.len(), 4, "{kf:?}");
    assert!(
        kf[0] < 1.0 && (kf[2] - kf[0] - 4.0).abs() < 0.001,
        "keyframes every 2 s from the start of the title: {kf:?}"
    );
    let id = mgr
        .start(StartOpts {
            start_secs: 5,
            duration_secs: Some(8),
            ..opts(src.to_str().unwrap())
        })
        .await
        .unwrap();
    let manifest = mgr.manifest_path(&id).await.unwrap();
    wait_for(|| std::fs::read_to_string(&manifest).is_ok_and(|m| m.contains("#EXT-X-ENDLIST")))
        .await;
    let dir = manifest.parent().unwrap();
    let listed: Vec<String> = std::fs::read_to_string(&manifest)
        .unwrap()
        .lines()
        .filter(|l| l.starts_with("seg_"))
        .map(str::to_string)
        .collect();
    // From 0 this is four segments of 48 frames; from the keyframe at 4 s,
    // the last two.
    assert_eq!(listed, ["seg_00002.ts", "seg_00003.ts"]);
    let frames: Vec<usize> = listed
        .iter()
        .map(|seg| packet_times(&ffmpeg, &dir.join(seg), "v:0").len())
        .collect();
    assert_eq!(frames, [48, 48]);
    mgr.stop(&id).await;
}

#[tokio::test]
async fn only_a_copy_resume_past_segment_zero_seeks_to_a_keyframe() {
    let tmp = tempfile::tempdir().unwrap();
    let (mgr, opts) = warm_copy_title(&tmp).await;
    // Inside segment 0 the copy starts with the file: no seek at all.
    let id = mgr
        .start(StartOpts {
            start_secs: 1,
            ..opts.clone()
        })
        .await
        .unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
    assert!(!args.iter().any(|s| s == "-ss"), "{args:?}");
    assert!(!args.iter().any(|s| s == "-copypriorss"), "{args:?}");
    mgr.stop(&id).await;
    // A re-encode cuts where it is told to: whole-second seek, as before.
    let id = mgr
        .start(StartOpts {
            start_secs: 5,
            ..encode_opts_id(&opts.input_path, 8)
        })
        .await
        .unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
    assert_eq!(arg_after(&args, "-ss"), Some("4"), "{args:?}");
    assert!(!args.iter().any(|s| s == "-copypriorss"), "{args:?}");
    mgr.stop(&id).await;
}

/// Real ffmpeg, for the tests behind `requires-ffmpeg`: the same override
/// as `tests/real_ffmpeg.rs`. `None` (the test skips) when it cannot run.
#[cfg(feature = "requires-ffmpeg")]
fn real_ffmpeg() -> Option<String> {
    let bin = std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".into());
    let runs = std::process::Command::new(&bin)
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !runs {
        eprintln!("SKIP: {bin} is not runnable");
    }
    runs.then_some(bin)
}

/// `pts_time` of every packet of stream `sel` (`v:0`/`a:0`) in `file`.
#[cfg(feature = "requires-ffmpeg")]
fn packet_times(ffmpeg: &str, file: &std::path::Path, sel: &str) -> Vec<f64> {
    let ffprobe = std::env::var("TRANSCODER_FFPROBE_BIN")
        .unwrap_or_else(|_| crate::routes::ffprobe_bin(ffmpeg));
    let out = std::process::Command::new(ffprobe)
        .args(["-v", "error", "-select_streams", sel])
        .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
        .arg(file)
        .output()
        .expect("ffprobe");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .collect()
}

/// An H.264 clip with B-frames and a keyframe every 2 s at 24 fps, plus a
/// sine track; `output` picks the streams' codecs, the muxer and its path.
#[cfg(feature = "requires-ffmpeg")]
fn make_clip(ffmpeg: &str, secs: u32, output: &[&str]) {
    let made = std::process::Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .args([
            "-i",
            &format!("testsrc=size=320x240:rate=24:duration={secs}"),
        ])
        .args(["-f", "lavfi"])
        .args(["-i", &format!("sine=frequency=440:duration={secs}")])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt"])
        .args(["yuv420p", "-bf", "2", "-g", "48", "-keyint_min", "48"])
        .args(["-sc_threshold", "0"])
        .args(output)
        .status()
        .expect("spawn ffmpeg to build the fixture");
    assert!(made.success(), "ffmpeg failed to build the fixture");
}

/// What a warm copy-remux resume of `src` wrote, once ffmpeg finished: the
/// listed segments, each one's video packet times, and the audio packet
/// times of the first.
#[cfg(feature = "requires-ffmpeg")]
async fn real_warm_copy_resume(
    ffmpeg: &str,
    src: &std::path::Path,
    start_secs: u64,
    duration_secs: i64,
    audio_index: usize,
) -> (Vec<String>, Vec<Vec<f64>>, Vec<f64>) {
    let scratch = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 4,
        }),
        ffmpeg.to_string(),
        scratch.path().join("sessions"),
        HwEncoder::Cpu,
    );
    crate::keyframes::ensure(&mgr.cache_root, ffmpeg, src)
        .await
        .expect("keyframe probe");
    let id = mgr
        .start(StartOpts {
            start_secs,
            duration_secs: Some(duration_secs),
            plan: TranscodePlan::Transcode {
                video: VideoOp::Copy,
                audio: AudioOp::Copy,
                subtitle: SubtitleOp::None,
                segment_format: crate::plan::SegmentFormat::MpegTs,
                audio_index,
                extra_audio: Vec::new(),
                alt_audio: Vec::new(),
                reason: "test".into(),
            },
            ..opts(src.to_str().unwrap())
        })
        .await
        .unwrap();
    let manifest = mgr.manifest_path(&id).await.unwrap();
    wait_for(|| std::fs::read_to_string(&manifest).is_ok_and(|m| m.contains("#EXT-X-ENDLIST")))
        .await;
    let dir = manifest.parent().unwrap();
    let listed: Vec<String> = std::fs::read_to_string(&manifest)
        .unwrap()
        .lines()
        .filter(|l| l.starts_with("seg_"))
        .map(str::to_string)
        .collect();
    let video = listed
        .iter()
        .map(|seg| packet_times(ffmpeg, &dir.join(seg), "v:0"))
        .collect();
    let first_audio = listed
        .first()
        .map(|seg| packet_times(ffmpeg, &dir.join(seg), "a:0"))
        .unwrap_or_default();
    // A resume that ran to its end is served as ended, once the child has
    // exited cleanly: the on-disk playlist and the synthesized whole-title
    // one alike.
    let mut served = String::new();
    for _ in 0..1000 {
        // On-disk HLS can contain #EXT-X-ENDLIST before the supervisor observes
        // ffmpeg's clean exit, during which media_playlist returns WouldBlock.
        match mgr.media_playlist(&id).await.unwrap() {
            Ok(bytes) => {
                served = String::from_utf8(bytes).unwrap();
                if served.contains("#EXT-X-ENDLIST") {
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => panic!("media_playlist failed: {err:?}"),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(served.contains("#EXT-X-ENDLIST"), "{served}");
    let whole = mgr.vod_manifest(&id).await.expect("a whole-title playlist");
    assert!(whole.trim_end().ends_with("#EXT-X-ENDLIST"), "{whole}");
    mgr.stop(&id).await;
    (listed, video, first_audio)
}

// The exact seek on the other containers a copy-remux resume meets: an
// ordinary MPEG-TS (seeks by DTS, starts at 1.4 s) and an MP4 that is not
// direct-played (seeks by PTS). 8 s, resumed at 5 s: the copy starts on
// the keyframe 4 s in, and its first segment has video and audio together.
#[cfg(feature = "requires-ffmpeg")]
#[tokio::test]
async fn real_ffmpeg_warm_copy_resume_starts_on_its_keyframe_in_mpegts_and_mp4() {
    let Some(ffmpeg) = real_ffmpeg() else { return };
    let tmp = tempfile::tempdir().unwrap();
    for (name, muxer, audio_lead) in [("plain.ts", "mpegts", 0.1), ("plain.mp4", "mp4", 0.1)] {
        let src = tmp.path().join(name);
        make_clip(
            &ffmpeg,
            8,
            &["-c:a", "aac", "-f", muxer, src.to_str().unwrap()],
        );
        let (listed, video, first_audio) = real_warm_copy_resume(&ffmpeg, &src, 5, 8, 0).await;
        assert_eq!(
            video.iter().map(Vec::len).collect::<Vec<_>>(),
            [48, 48],
            "{name}: two segments of 48 frames from the keyframe at 4 s: {listed:?}"
        );
        // On the title's timeline both containers number them alike.
        assert_eq!(listed, ["seg_00002.ts", "seg_00003.ts"], "{name}");
        let start = |t: &[f64]| t.iter().copied().fold(f64::INFINITY, f64::min);
        let lead = start(&video[0]) - start(&first_audio);
        assert!(
            (-0.1..=audio_lead).contains(&lead),
            "{name}: audio and video of the first segment start {lead} s apart"
        );
    }
}

// A transport stream whose PTS wraps 4.7 s in, with two audio tracks of
// which the second is played. The exact seek made ffmpeg 6.1 copy nothing
// (see keyframes::exact_seek_trusted); main's whole-second seek plays.
#[cfg(feature = "requires-ffmpeg")]
#[tokio::test]
async fn real_ffmpeg_warm_copy_resume_past_a_pts_wrap_still_copies_video_and_audio() {
    let Some(ffmpeg) = real_ffmpeg() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("wrap.ts");
    make_clip(
        &ffmpeg,
        12,
        &[
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "1:a",
            "-c:a:0",
            "aac",
            "-c:a:1",
            "ac3",
            "-output_ts_offset",
            "95439",
            "-muxdelay",
            "0",
            "-f",
            "mpegts",
            src.to_str().unwrap(),
        ],
    );
    for start_secs in [3, 6, 9] {
        let (listed, video, first_audio) =
            real_warm_copy_resume(&ffmpeg, &src, start_secs, 12, 1).await;
        let frames: usize = video.iter().map(Vec::len).sum();
        // Never later than the keyframe after the offset, never nothing.
        let latest = (12 - (start_secs as usize).div_ceil(2) * 2 - 2) * 24;
        assert!(
            frames >= latest && frames > 0,
            "resume at {start_secs} s copied {frames} video packets: {listed:?}"
        );
        assert!(
            !video[0].is_empty() && !first_audio.is_empty(),
            "resume at {start_secs} s: the first segment lacks video or audio"
        );
    }
}

// Rig finding 1, against real media: H.264 with B-frames in Matroska,
// keyframes every 2 s, resumed at 5 s with a warm keyframe cache. The
// copied video began at the keyframe at 2 s (144 packets instead of 96);
// with the audio re-encoded, the first segment then held no audio at all,
// which hls.js answers with a fatal bufferAppendError
// (seek-ac3-51-mkv-at-5).
#[cfg(feature = "requires-ffmpeg")]
#[tokio::test]
async fn real_ffmpeg_warm_copy_resume_starts_on_its_keyframe_with_audio() {
    let Some(ffmpeg) = real_ffmpeg() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("bframes.mkv");
    let made = std::process::Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=24:duration=8",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=8"])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .args([
            "-bf",
            "2",
            "-g",
            "48",
            "-keyint_min",
            "48",
            "-sc_threshold",
            "0",
        ])
        .args(["-c:a", "ac3"])
        .arg(&src)
        .status()
        .expect("spawn ffmpeg to build the fixture");
    assert!(made.success(), "ffmpeg failed to build the fixture");

    for audio in [AudioOp::Copy, AudioOp::EncodeAac { bitrate_kbps: 128 }] {
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            ffmpeg.clone(),
            tmp.path()
                .join(format!("sessions-{audio:?}").replace(' ', "")),
            HwEncoder::Cpu,
        );
        let kf = crate::keyframes::ensure(&mgr.cache_root, &ffmpeg, &src)
            .await
            .expect("keyframe probe");
        assert_eq!(
            kf.iter().map(|k| k.round()).collect::<Vec<_>>(),
            [0.0, 2.0, 4.0, 6.0],
            "the fixture's keyframes: {kf:?}"
        );
        let id = mgr
            .start(StartOpts {
                start_secs: 5,
                duration_secs: Some(8),
                plan: TranscodePlan::Transcode {
                    video: VideoOp::Copy,
                    audio: audio.clone(),
                    subtitle: SubtitleOp::None,
                    segment_format: crate::plan::SegmentFormat::MpegTs,
                    audio_index: 0,
                    extra_audio: Vec::new(),
                    alt_audio: Vec::new(),
                    reason: "test".into(),
                },
                ..opts(src.to_str().unwrap())
            })
            .await
            .unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        wait_for(|| std::fs::read_to_string(&manifest).is_ok_and(|m| m.contains("#EXT-X-ENDLIST")))
            .await;
        let dir = manifest.parent().unwrap();
        let listed: Vec<String> = std::fs::read_to_string(&manifest)
            .unwrap()
            .lines()
            .filter(|l| l.starts_with("seg_"))
            .map(str::to_string)
            .collect();
        // The grid: segment 2 is [4, 6), segment 3 is [6, 8).
        assert_eq!(listed, ["seg_00002.ts", "seg_00003.ts"], "{audio:?}");
        let video: Vec<Vec<f64>> = listed
            .iter()
            .map(|seg| packet_times(&ffmpeg, &dir.join(seg), "v:0"))
            .collect();
        assert_eq!(
            video.iter().map(Vec::len).collect::<Vec<_>>(),
            [48, 48],
            "{audio:?}: the copy must start on the keyframe at 4 s, 24 fps"
        );
        let first_audio = packet_times(&ffmpeg, &dir.join(&listed[0]), "a:0");
        assert!(
            !first_audio.is_empty(),
            "{audio:?}: the first segment has no audio"
        );
        let start = |t: &[f64]| t.iter().copied().fold(f64::INFINITY, f64::min);
        let lead = start(&video[0]) - start(&first_audio);
        assert!(
            (-0.1..=0.1).contains(&lead),
            "{audio:?}: audio and video of the first segment start {lead} s apart"
        );
        mgr.stop(&id).await;
    }
}

#[tokio::test]
async fn backfill_produces_a_segment_before_the_resume_point() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr
        .start(StartOpts {
            start_secs: 600,
            ..encode_opts_id("/lib/a.mkv", 7)
        })
        .await
        .unwrap();
    let dir = mgr
        .manifest_path(&id)
        .await
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    wait_for(|| dir.join("args.txt").exists()).await;
    assert!(
        !mgr.backfill(&id, 301).await,
        "just past the frontier: the encoder gets there"
    );
    std::fs::remove_file(dir.join("args.txt")).unwrap();
    assert!(
        mgr.backfill(&id, 30).await,
        "a scrub back before the resume point re-encodes from there"
    );
    let args = wait_for_args(&dir.join("args.txt"), |a| {
        a.iter().any(|s| s == "-start_number")
    })
    .await;
    assert_eq!(
        args[args.iter().position(|s| s == "-ss").unwrap() + 1],
        "60",
        "{args:?}"
    );
    assert_eq!(
        args[args.iter().position(|s| s == "-start_number").unwrap() + 1],
        "30",
        "{args:?}"
    );
    mgr.stop(&id).await;
}

// 2026-12-26: a UHD copy resumed at 3964 s. The player asked for a segment
// before the resume point, the restart went to the whole second below its
// start (3929.30 s gave 3929 s, inside the segment BEFORE), and from there
// on every file held the stretch the playlist gives the next number.
#[tokio::test]
async fn a_copy_backfill_starts_on_the_segment_the_clients_playlist_lists() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let input = tmp.path().join("ragged.mkv");
    std::fs::write(&input, b"x").unwrap();
    // Seconds apart, some closer together than one segment: from 0 every
    // keyframe after the first starts a segment.
    crate::keyframes::seed_for_test(
        &mgr.cache_root,
        &input,
        vec![0.0, 10.0, 12.0, 13.2, 18.0, 26.0, 27.5, 30.0],
    )
    .await;
    let id = mgr
        .start(StartOpts {
            start_secs: 27,
            duration_secs: Some(32),
            ..opts(input.to_str().unwrap())
        })
        .await
        .unwrap();
    let dir = mgr.manifest_path(&id).await.unwrap();
    let dir = dir.parent().unwrap();
    let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
    // Segment 5 starts at 26 s and ends at the keyframe at 27.5 s, which a
    // copy started at 26 s only cuts at when it cuts at every keyframe.
    assert_eq!(arg_after(&args, "-ss"), Some("25.998"), "{args:?}");
    assert_eq!(arg_after(&args, "-start_number"), Some("5"), "{args:?}");
    assert_eq!(arg_after(&args, "-hls_time"), Some("0.001"), "{args:?}");
    let playlist = mgr.vod_manifest(&id).await.expect("a whole-title playlist");
    let listed: Vec<&str> = playlist
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .collect();
    assert_eq!(
        listed,
        [
            "10.000000,",
            "2.000000,",
            "1.200000,",
            "4.800000,",
            "8.000000,",
            "1.500000,",
            "2.500000,",
            "2.000000,"
        ],
        "the segments a play from the start lists"
    );

    // Segment 3 is [13.2, 18): the copy restarts on that keyframe, under
    // that number, and cuts at 18, 26, 27.5 and 30 s as the list says.
    std::fs::remove_file(dir.join("args.txt")).unwrap();
    assert!(mgr.backfill(&id, 3).await);
    let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
    assert_eq!(arg_after(&args, "-ss"), Some("13.198"), "{args:?}");
    assert_eq!(arg_after(&args, "-start_number"), Some("3"), "{args:?}");
    assert_eq!(arg_after(&args, "-hls_time"), Some("2"), "{args:?}");

    // Segment 2 is [12, 13.2), shorter than the default segment length.
    std::fs::remove_file(dir.join("args.txt")).unwrap();
    assert!(mgr.backfill(&id, 2).await);
    let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
    assert_eq!(arg_after(&args, "-ss"), Some("11.998"), "{args:?}");
    assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
    assert_eq!(arg_after(&args, "-hls_time"), Some("0.001"), "{args:?}");

    // The client does not read its playlist again, so it must not change.
    assert_eq!(mgr.vod_manifest(&id).await, Some(playlist));
    mgr.stop(&id).await;
}

// The same against real media, by what is in the files: the number of
// video frames under each segment number is the length the playlist gives
// that number, at the resume and after each backfill.
#[cfg(feature = "requires-ffmpeg")]
#[tokio::test]
async fn real_ffmpeg_a_copy_backfill_writes_the_segments_the_playlist_lists() {
    let Some(ffmpeg) = real_ffmpeg() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("ragged.mkv");
    // 20 s at 24 fps, keyframes at 0, 5, 6.25, 7, 11, 12.5 and 16 s.
    let made = std::process::Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .args(["-i", "testsrc=size=320x240:rate=24:duration=20"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=20"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt"])
        .args(["yuv420p", "-bf", "2", "-g", "480", "-keyint_min", "480"])
        .args(["-sc_threshold", "0", "-force_key_frames"])
        .args(["5,6.25,7,11,12.5,16", "-c:a", "aac"])
        .arg(&src)
        .status()
        .expect("spawn ffmpeg to build the fixture");
    assert!(made.success(), "ffmpeg failed to build the fixture");
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 4,
        }),
        ffmpeg.clone(),
        tmp.path().join("sessions"),
        HwEncoder::Cpu,
    );
    let kf = crate::keyframes::ensure(&mgr.cache_root, &ffmpeg, &src)
        .await
        .expect("keyframe probe");
    assert_eq!(
        kf.iter()
            .map(|k| (k * 4.0).round() / 4.0)
            .collect::<Vec<_>>(),
        [0.0, 5.0, 6.25, 7.0, 11.0, 12.5, 16.0],
        "the fixture's keyframes: {kf:?}"
    );
    // Resumed at 12 s: in segment 4, which starts at 11 s and is 1.5 s long.
    let id = mgr
        .start(StartOpts {
            start_secs: 12,
            duration_secs: Some(20),
            ..opts(src.to_str().unwrap())
        })
        .await
        .unwrap();
    let manifest = mgr.manifest_path(&id).await.unwrap();
    let playlist = mgr.vod_manifest(&id).await.expect("a whole-title playlist");
    // The frames from each keyframe to the next. The playlist lists those
    // lengths (to a frame: the title's clock starts with its audio).
    const FRAMES: [usize; 7] = [120, 30, 18, 96, 36, 84, 96];
    let listed: Vec<usize> = playlist
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .map(|d| (d.trim_end_matches(',').parse::<f64>().unwrap() * 24.0).round() as usize)
        .collect();
    assert!(
        listed.len() == FRAMES.len() && listed.iter().zip(FRAMES).all(|(l, f)| l.abs_diff(f) <= 1),
        "{playlist}"
    );

    // Once the copy that starts with segment `first` has finished: the
    // video frames in each file it wrote, by segment number.
    let written = async |first: u64| {
        let on_disk = || std::fs::read_to_string(&manifest).unwrap_or_default();
        wait_for(|| {
            let text = on_disk();
            text.contains("#EXT-X-ENDLIST") && text.lines().find_map(segment_index) == Some(first)
        })
        .await;
        on_disk()
            .lines()
            .filter_map(|l| segment_index(l).map(|i| (i, l.to_string())))
            .map(|(i, name)| {
                let file = manifest.parent().unwrap().join(name);
                (i as usize, packet_times(&ffmpeg, &file, "v:0").len())
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(written(4).await, [(4, 36), (5, 84), (6, 96)]);
    // The player asks for the segment before the resume point, then for
    // one further back that is shorter than the default segment length.
    for first in [3, 1] {
        assert!(mgr.backfill(&id, first).await, "segment {first}");
        let files = written(first).await;
        assert_eq!(
            files,
            (first as usize..7)
                .map(|i| (i, FRAMES[i]))
                .collect::<Vec<_>>(),
            "after a backfill of segment {first}"
        );
    }
    assert_eq!(mgr.vod_manifest(&id).await, Some(playlist));
    mgr.stop(&id).await;
}

// A copy's segments run from one source keyframe to the next, so they are
// seldom HLS_SEGMENT_SECS long. A crash respawn counted 2 s for each one
// the dead child had finished: here it went on at 4 s under the number of
// the segment that starts at 12 s, and cut every 2 s from there.
#[tokio::test]
async fn a_crashed_copy_goes_on_at_the_keyframe_of_its_next_playlist_segment() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_crash_once_stub(tmp.path()));
    let input = tmp.path().join("ragged.mkv");
    std::fs::write(&input, b"x").unwrap();
    let kf = vec![0.0, 10.0, 12.0, 13.2, 18.0, 26.0, 27.5, 30.0];
    crate::keyframes::seed_for_test(&mgr.cache_root, &input, kf.clone()).await;
    let id = mgr
        .start(StartOpts {
            duration_secs: Some(32),
            ..opts(input.to_str().unwrap())
        })
        .await
        .unwrap();
    let dir = session_dir(&mgr, &id).await;
    // The first child listed segments 0 and 1 and died; the second records
    // its argv. Segment 2 is [12, 13.2): shorter than the default segment
    // length, so the copy that starts there cuts at every keyframe.
    let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
    assert_eq!(arg_after(&args, "-ss"), Some("11.998"), "{args:?}");
    assert_eq!(arg_after(&args, "-hls_time"), Some("0.001"), "{args:?}");
    // It appends to the list that starts with segment 0 (see crash_resume).
    assert!(args.iter().any(|s| s.contains("append_list")), "{args:?}");
    assert_eq!(arg_after(&args, "-start_number"), None, "{args:?}");
    assert_eq!(mgr.sessions.lock().await[&id].start_number, 2);
    assert_eq!(mgr.list().await[0].start_secs, 12);
    // The playlist is still the one a play from the start lists, with the
    // seam marked.
    let whole = crate::vod_manifest::synthesize_copy(&kf, 32.0, 0, false).unwrap();
    assert_eq!(
        mgr.vod_manifest(&id).await,
        Some(crate::vod_manifest::mark_discontinuities(whole, &[2]))
    );
    mgr.stop(&id).await;
}

#[tokio::test]
async fn a_resumed_copy_that_crashes_twice_stays_on_the_playlist_its_client_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let input = tmp.path().join("ragged.mkv");
    std::fs::write(&input, b"x").unwrap();
    crate::keyframes::seed_for_test(
        &mgr.cache_root,
        &input,
        vec![0.0, 10.0, 12.0, 13.2, 18.0, 26.0, 27.5, 30.0],
    )
    .await;
    // Resumed at 13 s: in segment 2, which starts at 12 s.
    let id = mgr
        .start(StartOpts {
            start_secs: 13,
            duration_secs: Some(32),
            ..opts(input.to_str().unwrap())
        })
        .await
        .unwrap();
    let dir = session_dir(&mgr, &id).await;
    let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
    assert_eq!(arg_after(&args, "-ss"), Some("11.998"), "{args:?}");
    assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
    let playlist = mgr.vod_manifest(&id).await.expect("a whole-title playlist");

    // The child dies with segments 2..=`last` listed and the next one
    // half-written; the argv of the one that takes over, and that child.
    let crash_after = async |last: u64| {
        // The stub writes seg_00000.ts last: once it is there, the stub
        // overwrites nothing of what is laid out here.
        wait_for(|| dir.join("seg_00000.ts").exists()).await;
        for name in ["seg_00000.ts", "args.txt"] {
            std::fs::remove_file(dir.join(name)).unwrap();
        }
        let mut listed = String::from("#EXTM3U\n");
        for i in 2..=last + 1 {
            std::fs::write(dir.join(format!("seg_{i:05}.ts")), b"seg").unwrap();
            if i <= last {
                listed.push_str(&format!("#EXTINF:2.0,\nseg_{i:05}.ts\n"));
            }
        }
        std::fs::write(dir.join("index.m3u8"), listed).unwrap();
        let Respawn::Ok(child) = mgr.respawn(&id, RespawnMode::Crash).await else {
            panic!("crash respawn failed")
        };
        (wait_for_args(&dir.join("args.txt"), |_| true).await, child)
    };

    // Segments 2 [12, 13.2) and 3 [13.2, 18) are 6 s together, not 4:
    // segment 4 starts on the keyframe at 18 s, and the default
    // -hls_time cuts at 26, 27.5 and 30 s from there, as the list says.
    let (args, mut first) = crash_after(3).await;
    assert_eq!(arg_after(&args, "-ss"), Some("17.998"), "{args:?}");
    assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
    assert_eq!(arg_after(&args, "-hls_time"), Some("2"), "{args:?}");
    assert_eq!(mgr.list().await[0].start_secs, 18);

    // It dies in turn with segment 4 [18, 26) finished. Segment 5 is
    // [26, 27.5), which only a copy that cuts at every keyframe writes.
    let (args, mut second) = crash_after(4).await;
    assert_eq!(arg_after(&args, "-ss"), Some("25.998"), "{args:?}");
    assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
    assert_eq!(arg_after(&args, "-hls_time"), Some("0.001"), "{args:?}");
    assert_eq!(mgr.sessions.lock().await[&id].start_number, 5);

    // The client does not read its playlist again: a later copy of it
    // differs only by the two seams.
    assert_eq!(
        mgr.vod_manifest(&id).await,
        Some(crate::vod_manifest::mark_discontinuities(playlist, &[4, 5]))
    );
    kill_child(&mut first, &id).await;
    kill_child(&mut second, &id).await;
    mgr.stop(&id).await;
}

// The same against real media, by what is in the files: after each crash
// every segment number, old and new, holds the frames the playlist gives it.
#[cfg(feature = "requires-ffmpeg")]
#[tokio::test]
async fn real_ffmpeg_a_crashed_copy_goes_on_writing_the_segments_the_playlist_lists() {
    let Some(ffmpeg) = real_ffmpeg() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("ragged.mkv");
    // 20 s at 24 fps, keyframes at 0, 5, 6.25, 7, 11, 12.5 and 16 s.
    let made = std::process::Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .args(["-i", "testsrc=size=320x240:rate=24:duration=20"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=20"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt"])
        .args(["yuv420p", "-bf", "2", "-g", "480", "-keyint_min", "480"])
        .args(["-sc_threshold", "0", "-force_key_frames"])
        .args(["5,6.25,7,11,12.5,16", "-c:a", "aac"])
        .arg(&src)
        .status()
        .expect("spawn ffmpeg to build the fixture");
    assert!(made.success(), "ffmpeg failed to build the fixture");
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 4,
        }),
        ffmpeg.clone(),
        tmp.path().join("sessions"),
        HwEncoder::Cpu,
    );
    crate::keyframes::ensure(&mgr.cache_root, &ffmpeg, &src)
        .await
        .expect("keyframe probe");
    let id = mgr
        .start(StartOpts {
            duration_secs: Some(20),
            ..opts(src.to_str().unwrap())
        })
        .await
        .unwrap();
    let manifest = mgr.manifest_path(&id).await.unwrap();
    let playlist = mgr.vod_manifest(&id).await.expect("a whole-title playlist");
    // The frames from each keyframe to the next: the segments from 0.
    const FRAMES: [usize; 7] = [120, 30, 18, 96, 36, 84, 96];
    let on_disk = || std::fs::read_to_string(&manifest).unwrap_or_default();
    let written = || {
        on_disk()
            .lines()
            .filter_map(|l| segment_index(l).map(|i| (i, l.to_string())))
            .map(|(i, name)| {
                let file = manifest.parent().unwrap().join(name);
                (i as usize, packet_times(&ffmpeg, &file, "v:0").len())
            })
            .collect::<Vec<_>>()
    };
    let whole: Vec<(usize, usize)> = FRAMES.into_iter().enumerate().collect();
    wait_for(|| on_disk().contains("#EXT-X-ENDLIST")).await;
    assert_eq!(written(), whole, "the copy from the start");

    // A child that dies with `next` segments listed leaves that list and
    // a half-written file. Segment 2 is 0.75 s long, so the copy that goes
    // on there cuts at every keyframe; the one for segment 5 need not.
    for next in [2u64, 5] {
        let mut listed = String::new();
        for line in on_disk().lines() {
            listed.push_str(line);
            listed.push('\n');
            if segment_index(line) == Some(next - 1) {
                break;
            }
        }
        std::fs::write(&manifest, listed).unwrap();
        let Respawn::Ok(mut child) = mgr.respawn(&id, RespawnMode::Crash).await else {
            panic!("crash respawn failed")
        };
        assert!(child.wait().await.unwrap().success(), "segment {next}");
        assert_eq!(written(), whole, "after a crash before segment {next}");
    }
    assert_eq!(
        mgr.vod_manifest(&id).await,
        Some(crate::vod_manifest::mark_discontinuities(playlist, &[2, 5]))
    );
    mgr.stop(&id).await;
}

#[tokio::test]
async fn an_off_grid_copy_session_keeps_its_on_disk_playlist_after_the_cache_warms() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let input = tmp.path().join("copy.mkv");
    std::fs::write(&input, b"x").unwrap();
    let id = mgr
        .start(StartOpts {
            start_secs: 60,
            duration_secs: Some(180),
            ..opts(input.to_str().unwrap())
        })
        .await
        .unwrap();
    crate::keyframes::seed_for_test(
        &mgr.cache_root,
        &input,
        (0..36).map(|i| f64::from(i) * 5.0).collect(),
    )
    .await;
    assert_eq!(
        mgr.vod_manifest(&id).await,
        None,
        "its segments are numbered from the resume point, not the grid"
    );
    mgr.stop(&id).await;
}

#[tokio::test]
async fn client_bitrate_cap_reaches_the_encoder_and_survives_a_respawn() {
    // The grant's cap must ride StartOpts -> Session -> every spawn's argv,
    // or a seek would silently drop the viewer's Quality pick.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr
        .start(StartOpts {
            client_max_kbps: Some(4_000),
            ..encode_opts_id("/lib/capped.mkv", 9)
        })
        .await
        .unwrap();
    let manifest = mgr.manifest_path(&id).await.unwrap();
    wait_for(|| manifest.exists()).await;
    let args = manifest.parent().unwrap().join("args.txt");
    let capped = |a: &[String]| a.windows(2).any(|w| w[0] == "-maxrate" && w[1] == "3744k");
    wait_for_args(&args, |a| capped(a)).await;

    assert!(mgr.seek(&id, 60).await, "seek must succeed");
    wait_for_args(&args, |a| {
        capped(a) && a.windows(2).any(|w| w[0] == "-ss" && w[1] == "60")
    })
    .await;
    mgr.stop(&id).await;
}

#[tokio::test]
async fn idle_sweep_reaps_stale_session() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();

    // Backdate last_seen well past the 30s idle window.
    {
        let mut g = mgr.sessions.lock().await;
        g.get_mut(&id).unwrap().last_seen = now_secs().saturating_sub(120);
    }
    let reaped = mgr.sweep_idle().await;
    assert_eq!(reaped, vec![id]);
    assert!(mgr.is_empty().await, "stale session must be reaped");
}

#[tokio::test]
async fn fresh_session_is_not_reaped() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let reaped = mgr.sweep_idle().await;
    assert!(
        reaped.is_empty(),
        "a just-started session must survive the sweep"
    );
    assert_eq!(mgr.len().await, 1);
    mgr.stop(&id).await;
}

#[tokio::test]
async fn busy_when_global_cap_exhausted() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 1,
            max_cpu: 1,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        HwEncoder::VideoToolbox,
    );
    let _id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    let err = mgr.start(opts("/lib/b.mkv")).await.unwrap_err();
    assert!(
        matches!(err, StartError::Busy(_)),
        "second start past cap must be Busy"
    );
}

fn remux_opts_id(input: &str, media_id: i64) -> StartOpts {
    StartOpts {
        source_avg_kbps: None,
        client_max_kbps: None,
        source_profile: None,
        source_odd_size: false,
        source_hdr: false,
        media_id,
        ..opts(input)
    }
}

fn encode_opts_id(input: &str, media_id: i64) -> StartOpts {
    StartOpts {
        source_avg_kbps: None,
        client_max_kbps: None,
        media_kind: "movie".into(),
        media_id,
        sub: "plex:42".into(),
        input_path: input.into(),
        plan: TranscodePlan::Transcode {
            segment_format: crate::plan::SegmentFormat::MpegTs,
            video: VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            audio: AudioOp::Copy,
            subtitle: SubtitleOp::None,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "test".into(),
        },
        start_secs: 0,
        source_codec: Some("hevc".into()),
        source_profile: None,
        source_odd_size: false,
        source_hdr: false,
        duration_secs: None,
        owner: None,
        device: None,
        subtitle: None,
        audio_tracks: Vec::new(),
        subtitle_tracks: Vec::new(),
    }
}

#[tokio::test]
async fn vod_manifest_synthesized_only_for_reencode_not_copy() {
    // Regression: Arcane S1E1 (HEVC Main 10 mkv) failed on AVPlayer with
    // CoreMediaErrorDomain -4 because the HEVC-copy fMP4 path got a
    // synthesized UNIFORM manifest (ceil(dur/2) equal-length segments) while
    // ffmpeg actually cut at source keyframes into far fewer, ragged
    // segments. A copy session may ONLY synthesize from the real keyframe
    // map; with NO cached keyframes (as here — the inputs don't exist) it
    // must fall back to the on-disk playlist (vod_manifest → None). The
    // cache-HIT path is covered by `copy_vod_synthesized_when_keyframes_cached`.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 4,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        HwEncoder::Cpu,
    );

    // H264 copy → TS remux: variable segments → no synthesis.
    let copy_ts = mgr
        .start(StartOpts {
            duration_secs: Some(600),
            source_profile: None,
            source_odd_size: false,
            source_hdr: false,
            ..remux_opts_id("/lib/copy_ts.mkv", 1)
        })
        .await
        .unwrap();
    assert!(
        mgr.vod_manifest(&copy_ts).await.is_none(),
        "copy-to-TS remux must serve the real playlist, not a synthesized uniform one"
    );

    // HEVC copy → fMP4: the Arcane case. Variable segments → no synthesis.
    let hevc_fmp4 = mgr
        .start(StartOpts {
            duration_secs: Some(600),
            source_profile: None,
            source_odd_size: false,
            source_hdr: false,
            plan: TranscodePlan::Transcode {
                video: VideoOp::Copy,
                audio: AudioOp::Copy,
                subtitle: SubtitleOp::None,
                segment_format: crate::plan::SegmentFormat::Fmp4,
                audio_index: 0,
                extra_audio: Vec::new(),
                alt_audio: Vec::new(),
                reason: "hevc copy".into(),
            },
            ..remux_opts_id("/lib/arcane.mkv", 2)
        })
        .await
        .unwrap();
    assert!(
        mgr.vod_manifest(&hevc_fmp4).await.is_none(),
        "HEVC-copy fMP4 must serve the real playlist (Arcane -4 regression)"
    );

    // Re-encode → forced keyframes → uniform segments → synthesis is correct.
    let encode = mgr
        .start(StartOpts {
            duration_secs: Some(600),
            source_profile: None,
            source_odd_size: false,
            source_hdr: false,
            ..encode_opts_id("/lib/encode.mkv", 3)
        })
        .await
        .unwrap();
    let m = mgr
        .vod_manifest(&encode)
        .await
        .expect("a re-encode synthesizes a finite VOD playlist");
    assert!(m.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
    assert!(m.trim_end().ends_with("#EXT-X-ENDLIST"));
}

/// ffprobe's answer to the header probe for The Lego Movie: UHD HDR10,
/// Main 10 at the high tier and level 5.1, 23.976 fps.
const HDR10_HEADER: &str = r#"{"streams": [{"codec_name": "hevc", "color_transfer": "smpte2084", "r_frame_rate": "24000/1001", "avg_frame_rate": "24000/1001", "extradata": "\n00000000: 0122 2000 0000 9000 0000 0000 99f0 00fc  .\" .............\n"}]}"#;

/// A manager whose ffmpeg stub has an `ffprobe` beside it that answers the
/// header probe with `header` (an empty one fails it), and the path of a
/// source file with a warm keyframe cache.
async fn manager_with_header_probe(
    tmp: &tempfile::TempDir,
    header: &str,
) -> (SessionManager, String) {
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // `ffprobe_bin` looks beside a binary that is named `ffmpeg`.
    let ffmpeg = bin.join("ffmpeg");
    std::fs::rename(write_stub(&bin, "run"), &ffmpeg).unwrap();
    let ffprobe = bin.join("ffprobe");
    let answer = match header {
        "" => String::new(),
        header => format!(
            "case \" $* \" in *\" -show_data \"*) cat <<'EOF'\n{header}\nEOF\nexit 0;; esac\n"
        ),
    };
    std::fs::write(&ffprobe, format!("#!/bin/sh\n{answer}exit 1\n")).unwrap();
    std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Linux: a thread forking while the stub was open for writing makes
    // exec fail ETXTBSY until that child execs. One clean exec settles it.
    for _ in 0..100 {
        match std::process::Command::new(&ffprobe).status() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            r => {
                r.unwrap();
                break;
            }
        }
    }
    let tmp_root = tmp.path().join("s");
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 4,
        }),
        ffmpeg.to_string_lossy().into_owned(),
        tmp_root.clone(),
        HwEncoder::Cpu,
    );
    let src = tmp.path().join("movie.mkv");
    std::fs::write(&src, b"an identity anchor for the keyframe cache").unwrap();
    crate::keyframes::seed_for_test(
        &tmp_root.join(crate::keyframes::KFCACHE_DIRNAME),
        &src,
        vec![0.0, 1.084, 11.511, 13.347, 23.774, 25.943],
    )
    .await;
    (mgr, src.to_string_lossy().into_owned())
}

/// `src` as a video copy with one copied E-AC-3 track and a text subtitle.
fn subtitled_copy(src: &str, source_hdr: bool, media_id: i64) -> StartOpts {
    StartOpts {
        duration_secs: Some(30),
        source_hdr,
        subtitle: Some(SidecarSubtitle {
            source_index: 2,
            language: Some("eng".into()),
            forced: false,
        }),
        audio_tracks: vec![media_core::models::AudioTrack {
            index: 1,
            codec: Some("eac3".into()),
            channels: Some(6),
            language: Some("eng".into()),
            title: None,
        }],
        plan: TranscodePlan::Transcode {
            video: VideoOp::Copy,
            audio: AudioOp::Copy,
            subtitle: SubtitleOp::None,
            segment_format: crate::plan::SegmentFormat::Fmp4,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "hevc copy".into(),
        },
        ..remux_opts_id(src, media_id)
    }
}

/// Start `opts`, put its extracted subtitle on disk, and ask for the
/// native master.
async fn started_master(mgr: &SessionManager, opts: StartOpts) -> (SessionId, Option<String>) {
    let id = mgr.start(opts).await.unwrap();
    let dir = mgr.sessions.lock().await[&id].dir.clone();
    std::fs::write(dir.join(SIDECAR_SUBTITLE_NAME), "WEBVTT\n\n").unwrap();
    let master = mgr.native_master(&id).await;
    (id, master)
}

// 2026-12-26: The Lego Movie (UHD HDR10 remux, two SubRip tracks) played
// its first session on the Apple TV and failed every later one. By then
// its subtitles were cached, so those sessions got a master, and the
// master's variant carried no VIDEO-RANGE: AVPlayer failed the item with
// CoreMediaErrorDomain -12927 as soon as it had read the init segment.
// Declared as below, the real AVPlayer played it and listed its subtitles.
#[tokio::test]
async fn hdr_copy_master_declares_range_frame_rate_and_codecs() {
    let tmp = tempfile::tempdir().unwrap();
    let (mgr, src) = manager_with_header_probe(&tmp, HDR10_HEADER).await;

    // The same file as SDR: the master it always had, nothing declared.
    let (sdr, sdr_master) = started_master(&mgr, subtitled_copy(&src, false, 7)).await;
    let sdr_master = sdr_master.expect("an SDR copy with a subtitle on disk gets a master");
    let variant = "#EXT-X-STREAM-INF:BANDWIDTH=6000000,SUBTITLES=\"subs\"\n";
    assert!(sdr_master.contains(variant), "{sdr_master}");
    mgr.stop(&sdr).await;

    // As HDR: the same master, with the variant saying what the video is.
    let (hdr, hdr_master) = started_master(&mgr, subtitled_copy(&src, true, 8)).await;
    assert_eq!(
        hdr_master.expect("an HDR copy whose stream facts are known gets a master"),
        sdr_master.replace(
            variant,
            "#EXT-X-STREAM-INF:BANDWIDTH=6000000,SUBTITLES=\"subs\",\
                 CODECS=\"hvc1.2.4.H153.90,ec-3\",FRAME-RATE=23.976,VIDEO-RANGE=PQ\n"
        )
    );
    mgr.stop(&hdr).await;
}

#[tokio::test]
async fn hdr_copy_is_served_without_a_native_master_when_a_fact_is_unknown() {
    // ffprobe gives no answer; then one whose transfer is not an HDR one.
    let untagged = HDR10_HEADER.replace("smpte2084", "unknown");
    for header in ["", untagged.as_str()] {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, src) = manager_with_header_probe(&tmp, header).await;
        let (hdr, master) = started_master(&mgr, subtitled_copy(&src, true, 8)).await;
        assert_eq!(
            master, None,
            "a master with no VIDEO-RANGE fails an HDR item in AVPlayer"
        );
        // The plain whole-title playlist still resolves.
        assert!(mgr.vod_manifest(&hdr).await.is_some());
        mgr.stop(&hdr).await;
    }

    // The video is known, but not a copied audio track's codec, for a
    // plain HDR copy and for a Dolby Vision one; and a Dolby Vision copy
    // over an HLG base, which no real player has been measured on.
    let tmp = tempfile::tempdir().unwrap();
    let (mgr, src) = manager_with_header_probe(&tmp, HDR10_HEADER).await;
    let mut truehd = subtitled_copy(&src, true, 8);
    truehd.audio_tracks[0].codec = Some("truehd".into());
    let mut dolby_truehd = dolby_vision_copy(&src, 1, 9);
    dolby_truehd.audio_tracks[0].codec = Some("truehd".into());
    for opts in [truehd, dolby_truehd, dolby_vision_copy(&src, 4, 10)] {
        let (id, master) = started_master(&mgr, opts).await;
        assert_eq!(master, None);
        assert!(mgr.vod_manifest(&id).await.is_some());
        mgr.stop(&id).await;
    }

    // A record that says HDR10 over a stream whose header says HLG: the
    // two contradict each other, so neither is declared. The same stream
    // with no record is an HLG copy and gets its master.
    let tmp = tempfile::tempdir().unwrap();
    let hlg = HDR10_HEADER.replace("smpte2084", "arib-std-b67");
    let (mgr, src) = manager_with_header_probe(&tmp, &hlg).await;
    let (id, master) = started_master(&mgr, dolby_vision_copy(&src, 1, 8)).await;
    assert_eq!(master, None);
    assert!(mgr.vod_manifest(&id).await.is_some());
    mgr.stop(&id).await;
    let (id, master) = started_master(&mgr, subtitled_copy(&src, true, 9)).await;
    assert!(master.is_some_and(|m| m.contains(",VIDEO-RANGE=HLG\n")));
    mgr.stop(&id).await;
}

/// ffprobe's answer to the header probe for a UHD Dolby Vision profile 8
/// title over an HDR10 base: Main 10 at the main tier and level 5.0,
/// 23.976 fps.
const DOLBY_VISION_HEADER: &str = r#"{"streams": [{"codec_name": "hevc", "color_transfer": "smpte2084", "r_frame_rate": "24000/1001", "avg_frame_rate": "24000/1001", "extradata": "\n00000000: 0102 2000 0000 9000 0000 0000 96f0 00fc  .. .............\n"}]}"#;

/// `src` as a copied Dolby Vision profile 8 stream (level 6) over `base`,
/// with a copied AC-3 track, a copied AAC track beside it, and a text
/// subtitle: the tracks of the title the declaration was measured on.
fn dolby_vision_copy(src: &str, base: u8, media_id: i64) -> StartOpts {
    let mut opts = subtitled_copy(src, true, media_id);
    opts.audio_tracks[0].codec = Some("ac3".into());
    opts.audio_tracks.push(media_core::models::AudioTrack {
        index: 2,
        codec: Some("aac".into()),
        channels: Some(2),
        language: None,
        title: Some("Commentary".into()),
    });
    if let TranscodePlan::Transcode {
        video, extra_audio, ..
    } = &mut opts.plan
    {
        *video = VideoOp::CopyDolbyVision(crate::dovi::DoviP8 { level: 6, base });
        extra_audio.push((1, AudioOp::Copy));
    }
    opts
}

// 2026-12-26: a real profile 8 title over an HDR10 base, its init segment
// carrying the `dvvC` record and its segments the per-frame metadata,
// played on the real AVPlayer behind exactly this variant line and listed
// its subtitles. Until then such a copy got no master, so no subtitles in
// the Apple picker.
#[tokio::test]
async fn dolby_vision_copy_master_declares_its_hdr10_base_and_its_record() {
    let tmp = tempfile::tempdir().unwrap();
    let (mgr, src) = manager_with_header_probe(&tmp, DOLBY_VISION_HEADER).await;

    let (dolby, master) = started_master(&mgr, dolby_vision_copy(&src, 1, 8)).await;
    let master = master.expect("a Dolby Vision copy over an HDR10 base gets a master");
    // Byte for byte the playlist that player was given.
    assert_eq!(
        master,
        "#EXTM3U\n#EXT-X-VERSION:4\n\
             #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"eng\",LANGUAGE=\"eng\",\
             AUTOSELECT=YES,DEFAULT=NO,FORCED=NO,URI=\"subs.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=6000000,SUBTITLES=\"subs\",\
             CODECS=\"hvc1.2.4.L150.90,ac-3,mp4a.40.2\",\
             SUPPLEMENTAL-CODECS=\"dvh1.08.06/db1p\",FRAME-RATE=23.976,VIDEO-RANGE=PQ\n\
             media.m3u8\n"
    );
    mgr.stop(&dolby).await;

    // The same stream with no record is the HDR10 copy it always was: the
    // same master without the attribute.
    let mut hdr10 = dolby_vision_copy(&src, 1, 9);
    if let TranscodePlan::Transcode { video, .. } = &mut hdr10.plan {
        *video = VideoOp::Copy;
    }
    let (hdr10, hdr10_master) = started_master(&mgr, hdr10).await;
    assert_eq!(
        hdr10_master,
        Some(master.replace(",SUPPLEMENTAL-CODECS=\"dvh1.08.06/db1p\"", ""))
    );
    mgr.stop(&hdr10).await;
}

#[tokio::test]
async fn dolby_vision_copy_uses_complete_subtitles_instead_of_growing_picture_track() {
    let tmp = tempfile::tempdir().unwrap();
    let (mgr, src) = manager_with_header_probe(&tmp, DOLBY_VISION_HEADER).await;
    let mut opts = dolby_vision_copy(&src, 1, 8);
    let sidecar = opts.subtitle.take().unwrap();
    let id = mgr.start(opts).await.unwrap();
    let picture = media_core::models::SubtitleTrack {
        index: 3,
        codec: Some("hdmv_pgs_subtitle".into()),
        language: Some("eng".into()),
        title: None,
        forced: true,
    };

    assert!(!mgr.enable_native_picture(&id, &picture).await);
    assert!(mgr.native_picture_rendition(&id).await.is_none());
    assert!(mgr.vod_manifest(&id).await.is_some());

    let mut opts = dolby_vision_copy(&src, 1, 9);
    opts.subtitle = Some(sidecar);
    let (prepared, master) = started_master(&mgr, opts).await;
    let master = master.expect("a complete subtitle still gets a Dolby Vision master");
    assert!(master.contains("subs.m3u8"), "{master}");
    assert!(master.contains("SUPPLEMENTAL-CODECS"), "{master}");
    assert!(!master.contains("native-picture.m3u8"), "{master}");

    mgr.stop(&id).await;
    mgr.stop(&prepared).await;
}

#[tokio::test]
async fn hdr_master_switched_off_serves_an_hdr_copy_without_a_master() {
    let tmp = tempfile::tempdir().unwrap();
    let (mgr, src) = manager_with_header_probe(&tmp, HDR10_HEADER).await;
    // TRANSCODER_HDR_MASTER=0.
    let mgr = mgr.with_hdr_master(false);
    let (hdr, master) = started_master(&mgr, subtitled_copy(&src, true, 8)).await;
    assert_eq!(master, None);
    assert!(mgr.vod_manifest(&hdr).await.is_some());
    mgr.stop(&hdr).await;
    // A Dolby Vision copy is an HDR copy: the same switch covers it.
    let (dolby, master) = started_master(&mgr, dolby_vision_copy(&src, 1, 9)).await;
    assert_eq!(master, None);
    assert!(mgr.vod_manifest(&dolby).await.is_some());
    mgr.stop(&dolby).await;
}

#[tokio::test]
async fn copy_vod_synthesized_when_keyframes_cached() {
    // With a warm keyframe cache, an HEVC-copy fMP4 session DOES synthesize a
    // finite VOD playlist from the source keyframes — a real scrubber, never
    // "live". (Cold cache → None is covered above.)
    let tmp = tempfile::tempdir().unwrap();
    let tmp_root = tmp.path().join("s");
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 4,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp_root.clone(),
        HwEncoder::Cpu,
    );

    // A real source file so the cache's (mtime,size) identity check passes.
    let src = tmp.path().join("movie.mkv");
    std::fs::write(&src, b"not really a video, just an identity anchor").unwrap();
    let src_str = src.to_string_lossy().into_owned();
    crate::keyframes::seed_for_test(
        &tmp_root.join(crate::keyframes::KFCACHE_DIRNAME),
        &src,
        // A few ragged keyframes spanning [0, 30) (cf. the Goofy golden data).
        vec![0.0, 1.084, 11.511, 13.347, 23.774, 25.943],
    )
    .await;

    let sid = mgr
        .start(StartOpts {
            duration_secs: Some(30),
            source_profile: None,
            source_odd_size: false,
            source_hdr: false,
            plan: TranscodePlan::Transcode {
                video: VideoOp::Copy,
                audio: AudioOp::Copy,
                subtitle: SubtitleOp::None,
                segment_format: crate::plan::SegmentFormat::Fmp4,
                audio_index: 0,
                extra_audio: Vec::new(),
                alt_audio: Vec::new(),
                reason: "hevc copy".into(),
            },
            ..remux_opts_id(&src_str, 7)
        })
        .await
        .unwrap();

    let m = mgr
        .vod_manifest(&sid)
        .await
        .expect("cached keyframes → a synthesized VOD playlist");
    assert!(m.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
    assert!(m.trim_end().ends_with("#EXT-X-ENDLIST"));
    assert!(!m.contains("EVENT"));
    assert!(m.contains("seg_00000.m4s\n"), "fMP4 copy segments: {m}");
    // First segment runs to the first keyframe past the 2s grid (11.511s),
    // proving the ragged copy algorithm (not uniform 2s) drove synthesis.
    assert!(m.contains("#EXTINF:11.511000,\n"), "{m}");
    assert_eq!(mgr.media_start_secs(&sid).await, Some(0.0));

    // A resume at 15 s begins at the keyframe before it; without the
    // keyframe map the start is not known.
    let resumed = |input: &str, id: i64| StartOpts {
        duration_secs: Some(30),
        source_profile: None,
        start_secs: 15,
        plan: TranscodePlan::Transcode {
            video: VideoOp::Copy,
            audio: AudioOp::Copy,
            subtitle: SubtitleOp::None,
            segment_format: crate::plan::SegmentFormat::Fmp4,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "resume".into(),
        },
        ..remux_opts_id(input, id)
    };
    let copy = mgr.start(resumed(&src_str, 8)).await.unwrap();
    assert_eq!(mgr.media_start_secs(&copy).await, Some(13.347));
    let unmapped = tmp.path().join("other.mkv").to_string_lossy().into_owned();
    let unmapped = mgr.start(resumed(&unmapped, 9)).await.unwrap();
    assert_eq!(mgr.media_start_secs(&unmapped).await, None);

    // Mapped, but stamped from before zero: ffmpeg is not given the exact
    // keyframe, so where the copy begins is not known either, and claiming
    // the mapped one would put every subtitle off by up to a GOP.
    let early = tmp.path().join("early.mkv");
    std::fs::write(&early, b"another identity anchor").unwrap();
    crate::keyframes::seed_for_test(
        &tmp_root.join(crate::keyframes::KFCACHE_DIRNAME),
        &early,
        vec![-0.083, 1.084, 11.511, 13.347, 23.774, 25.943],
    )
    .await;
    let early = mgr
        .start(resumed(&early.to_string_lossy(), 10))
        .await
        .unwrap();
    assert_eq!(mgr.media_start_secs(&early).await, None);
}

/// Subtitle passes a stub counted: it fails every one, so nothing is ever
/// cached, and stays up as the live pipeline.
fn failing_subtitle_stub(tmp: &tempfile::TempDir) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let (stub, passes) = (tmp.path().join("fails.sh"), tmp.path().join("passes"));
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do last=\"$a\"; done\n\
             case \"$last\" in *.vtt|*.vtt.partial) echo \"$@\" >> '{}'; exit 1;; esac\n\
             exec sleep 30\n",
        passes.display()
    );
    std::fs::write(&stub, script).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    (stub, passes)
}

#[test]
fn play_ocr_setting_defaults_to_quick_and_bounds_numeric_overflow() {
    for quick in [None, Some("quick"), Some(" QUICK ")] {
        let p = PlayOcrPolicy::from_setting(quick).expect("quick default");
        assert_eq!(
            (
                p.rules.bytes_per_sec,
                p.rules.quiet,
                p.max_file_bytes,
                p.timeout,
                p.skip_own_quiet
            ),
            (
                QUICK_OCR_BYTES_PER_SEC,
                PLAY_OCR_QUIET,
                Some(QUICK_OCR_MAX_BYTES),
                Some(QUICK_OCR_TIMEOUT),
                true
            )
        );
    }
    let overflow = (u64::MAX / 1_000_000 + 1).to_string();
    let max = u64::MAX.to_string();
    for off in [
        "", "   ", "off", "OFF", "0", "fast", "-5", "1.5", &overflow, &max,
    ] {
        assert!(PlayOcrPolicy::from_setting(Some(off)).is_none(), "{off}");
    }
    let n = PlayOcrPolicy::from_setting(Some(" 50 ")).unwrap();
    assert_eq!(
        (
            n.rules.bytes_per_sec,
            n.rules.quiet,
            n.max_file_bytes,
            n.timeout,
            n.skip_own_quiet
        ),
        (50_000_000, PLAY_OCR_QUIET, None, None, false)
    );
}

fn ocr_stub(tmp: &tempfile::TempDir, ffmpeg_body: &str) -> (crate::subs::ocr::OcrTools, PathBuf) {
    let log = tmp.path().join("ocr_log");
    let ffmpeg = tmp.path().join("ocr_ffmpeg_stub.sh");
    let tesseract = tmp.path().join("ocr_tesseract_stub.sh");
    std::fs::write(
        &ffmpeg,
        format!("#!/bin/sh\necho x >> '{}'\n{ffmpeg_body}\n", log.display()),
    )
    .unwrap();
    std::fs::write(
            &tesseract,
            "#!/bin/sh\ncase \" $* \" in *\" --list-langs \"*) printf 'List of available languages (1):\\neng\\n'; exit 0;; esac\nexit 1\n",
        )
        .unwrap();
    for bin in [&ffmpeg, &tesseract] {
        std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (
        crate::subs::ocr::OcrTools {
            ffmpeg_bin: ffmpeg.to_string_lossy().into_owned(),
            tesseract_bin: Some(tesseract.to_string_lossy().into_owned()),
            threads: 1,
            background: None,
        },
        log,
    )
}

#[tokio::test]
async fn quick_ocr_enforces_size_cap_roots_symlinks_regular_files_and_overrides() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    let outside_dir = tmp.path().join("outside_dir");
    std::fs::create_dir_all(root.join("subdir")).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    let sized = |name: &str, len: u64| {
        let p = root.join(name);
        std::fs::File::create(&p).unwrap().set_len(len).unwrap();
        p.to_string_lossy().into_owned()
    };
    let at_cap = sized("edge.mkv", QUICK_OCR_MAX_BYTES);
    let over_cap = sized("film.mkv", QUICK_OCR_MAX_BYTES + 1);
    let outside_path = tmp.path().join("outside.mkv");
    std::fs::write(&outside_path, b"small").unwrap();
    let outside = outside_path.to_string_lossy().into_owned();
    let dir = root.join("subdir").to_string_lossy().into_owned();
    let file_link_path = root.join("link.mkv");
    std::os::unix::fs::symlink(&at_cap, &file_link_path).unwrap();
    let file_link = file_link_path.to_string_lossy().into_owned();
    std::fs::write(outside_dir.join("escape.mkv"), b"small").unwrap();
    std::os::unix::fs::symlink(&outside_dir, root.join("escape_dir")).unwrap();
    let dir_escape = root
        .join("escape_dir/escape.mkv")
        .to_string_lossy()
        .into_owned();

    let (tools, log) = ocr_stub(&tmp, "exit 1");
    let tracks = [media_core::models::SubtitleTrack {
        index: 2,
        codec: Some("hdmv_pgs_subtitle".into()),
        language: Some("eng".into()),
        title: None,
        forced: false,
    }];
    let mut quick = PlayOcrPolicy::quick();
    quick.rules.max_load = f64::INFINITY;
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"))
        .with_media_roots(vec![root])
        .with_play_ocr_policy(Some(quick));
    for p in [&over_cap, &dir, &outside, &file_link, &dir_escape] {
        mgr.direct_viewer_asked(p);
        assert!(
            !mgr.spawn_image_subtitles(p, &tracks, Some(&tools)).await,
            "{p}"
        );
    }
    assert!(!log.exists(), "rejected files must never launch OCR");
    let disabled = mgr.clone().with_play_ocr(None);
    disabled.direct_viewer_asked(&at_cap);
    assert!(
        !disabled
            .spawn_image_subtitles(&at_cap, &tracks, Some(&tools))
            .await
    );

    mgr.direct_viewer_asked(&at_cap);
    assert!(
        mgr.spawn_image_subtitles(&at_cap, &tracks, Some(&tools))
            .await
    );
    wait_for(|| !mgr.image_subtitles_running(&at_cap)).await;
    assert!(log.exists(), "at-cap regular file should invoke ffmpeg OCR");
    assert!(
        mgr.cached_subtitles(&at_cap).await.is_none(),
        "transient extraction failure must not be cached"
    );
    assert!(
        !mgr.spawn_image_subtitles(&at_cap, &tracks, Some(&tools))
            .await,
        "transient failure must enter retry cooldown"
    );

    let full = mgr.with_play_ocr(Some(PlayOcr {
        bytes_per_sec: 50_000_000,
        quiet: Duration::ZERO,
        max_load: f64::INFINITY,
    }));
    full.direct_viewer_asked(&over_cap);
    assert!(
        full.spawn_image_subtitles(&over_cap, &tracks, Some(&tools))
            .await
    );
    wait_for(|| !full.image_subtitles_running(&over_cap)).await;
    assert!(
        full.cached_subtitles(&over_cap).await.is_none(),
        "transient failure in full mode must not be cached"
    );
}

#[tokio::test]
async fn quick_ocr_skips_own_quiet_yields_to_other_or_load_and_times_out_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let clip = tmp.path().join("clip.mkv");
    let other = tmp.path().join("other.mkv");
    std::fs::write(&clip, b"small").unwrap();
    std::fs::write(&other, b"small").unwrap();
    let (clip_s, other_s) = (
        clip.to_string_lossy().into_owned(),
        other.to_string_lossy().into_owned(),
    );
    let mut quick = PlayOcrPolicy::quick();
    quick.rules.max_load = f64::INFINITY;
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let sid1 = mgr.start(opts(&clip_s)).await.unwrap();
    assert_eq!(mgr.read_turn(&clip_s, &quick).await, ReadTurn::Go);
    assert_eq!(
        mgr.read_turn(&clip_s, &PlayOcrPolicy::full(quick.rules))
            .await,
        ReadTurn::Wait
    );
    let sid2 = mgr
        .start(StartOpts {
            media_id: 8,
            ..opts(&other_s)
        })
        .await
        .unwrap();
    assert_eq!(mgr.read_turn(&clip_s, &quick).await, ReadTurn::Wait);
    mgr.stop(&sid2).await;

    let (tools, log) = ocr_stub(&tmp, "exec sleep 30");
    let tracks = [media_core::models::SubtitleTrack {
        index: 2,
        codec: Some("hdmv_pgs_subtitle".into()),
        language: Some("eng".into()),
        title: None,
        forced: false,
    }];
    let mut loaded = PlayOcrPolicy::quick();
    loaded.rules.max_load = -1.0;
    loaded.timeout = Some(Duration::from_millis(150));
    let mgr_loaded = mgr.clone().with_play_ocr_policy(Some(loaded));
    assert!(
        mgr_loaded
            .spawn_image_subtitles(&clip_s, &tracks, Some(&tools))
            .await
    );
    mgr_loaded.direct_viewer_asked(&clip_s);
    assert!(
        mgr_loaded
            .spawn_image_subtitles(&clip_s, &tracks, Some(&tools))
            .await
    );
    wait_for(|| !mgr_loaded.image_subtitles_running(&clip_s)).await;
    assert!(
        !log.exists(),
        "high load must pause before spawning subprocesses"
    );
    assert!(
        mgr_loaded.cached_subtitles(&clip_s).await.is_none(),
        "timed-out quick OCR must not publish cache"
    );
    assert!(
        !mgr_loaded
            .spawn_image_subtitles(&clip_s, &tracks, Some(&tools))
            .await,
        "timed-out file must stay in retry cooldown"
    );
    for i in 0..=MAX_IMAGE_RETRY_ENTRIES + 4 {
        mgr_loaded.note_image_retry(&format!("/f/{i}.mkv"));
    }
    assert_eq!(
        mgr_loaded.image_retry.lock().unwrap().len(),
        MAX_IMAGE_RETRY_ENTRIES
    );
    mgr.stop(&sid1).await;
}

#[test]
fn on_demand_ocr_policy_bounds_rate_timeout_and_honors_off() {
    let quick = PlayOcrPolicy::from_setting(None)
        .and_then(PlayOcrPolicy::on_demand)
        .expect("quick enables on-demand");
    assert_eq!(
        (
            quick.rules.bytes_per_sec,
            quick.rules.quiet,
            quick.max_file_bytes,
            quick.timeout,
            quick.skip_own_quiet
        ),
        (
            QUICK_OCR_BYTES_PER_SEC,
            PLAY_OCR_QUIET,
            None,
            Some(ON_DEMAND_OCR_TIMEOUT),
            true
        )
    );
    let capped = PlayOcrPolicy::from_setting(Some("50"))
        .and_then(PlayOcrPolicy::on_demand)
        .expect("numeric enables on-demand");
    assert_eq!(capped.rules.bytes_per_sec, QUICK_OCR_BYTES_PER_SEC);
    assert_eq!(capped.max_file_bytes, None);
    assert_eq!(capped.timeout, Some(ON_DEMAND_OCR_TIMEOUT));
    assert!(capped.skip_own_quiet);
    let low = PlayOcrPolicy::from_setting(Some("10"))
        .and_then(PlayOcrPolicy::on_demand)
        .expect("low rate kept");
    assert_eq!(low.rules.bytes_per_sec, 10_000_000);
    assert!(
        PlayOcrPolicy::from_setting(Some("off"))
            .and_then(PlayOcrPolicy::on_demand)
            .is_none()
    );
    assert!(
        PlayOcrPolicy::full(PlayOcr {
            bytes_per_sec: 0,
            quiet: PLAY_OCR_QUIET,
            max_load: f64::INFINITY,
        })
        .on_demand()
        .is_none()
    );
}

#[tokio::test]
async fn on_demand_ocr_handles_oversized_file_dedupes_honors_off_cancels_caches_and_busy() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    std::fs::create_dir_all(&root).unwrap();
    let over_cap_path = root.join("feature.mkv");
    std::fs::File::create(&over_cap_path)
        .unwrap()
        .set_len(QUICK_OCR_MAX_BYTES + 1)
        .unwrap();
    let over_cap = over_cap_path.to_string_lossy().into_owned();
    let second_path = root.join("second.mkv");
    std::fs::File::create(&second_path)
        .unwrap()
        .set_len(QUICK_OCR_MAX_BYTES + 1)
        .unwrap();
    let second = second_path.to_string_lossy().into_owned();
    let missing = root.join("missing.mkv").to_string_lossy().into_owned();

    let (tools, log) = ocr_stub(&tmp, "exec sleep 30");
    let pgs = [media_core::models::SubtitleTrack {
        index: 2,
        codec: Some("hdmv_pgs_subtitle".into()),
        language: Some("eng".into()),
        title: None,
        forced: true,
    }];
    let text_only = [media_core::models::SubtitleTrack {
        index: 2,
        codec: Some("subrip".into()),
        language: Some("eng".into()),
        title: None,
        forced: false,
    }];
    let claim = |sub: &str, role: &str| emerald_contracts::internal_principal::InternalClaims {
        iss: "eex".into(),
        sub: sub.into(),
        role: role.into(),
        auth_mode: "plex".into(),
        server_id: "s".into(),
        device_id: None,
        req_id: "r".into(),
        iat: 0,
        exp: i64::MAX,
    };
    let alice = claim("plex:alice", "user");
    let bob = claim("plex:bob", "user");
    let admin = claim("plex:admin", "admin");

    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"))
        .with_media_roots(vec![root])
        .with_quick_play_ocr_for_test();

    // Ordinary quick auto refuses oversized feature-length file.
    mgr.direct_viewer_asked(&second);
    assert!(!mgr.spawn_image_subtitles(&second, &pgs, Some(&tools)).await);
    assert!(!log.exists());

    // Mixed callers: a dev (None) direct poll never activates a verified caller.
    for verified in [&alice, &admin] {
        assert_eq!(
            mgr.request_image_subtitles(&second, &pgs, Some(&tools), Some(verified))
                .await,
            PictureReadOutcome::PlaybackInactive
        );
    }

    // Without an active watcher, on-demand refuses and does not fake a viewer.
    assert_eq!(
        mgr.request_image_subtitles(&over_cap, &pgs, Some(&tools), Some(&alice))
            .await,
        PictureReadOutcome::PlaybackInactive
    );
    assert!(
        !mgr.image_asked
            .lock()
            .unwrap()
            .keys()
            .any(|(p, _)| p == &over_cap)
    );

    // Explicit off refuses even with an active watcher.
    let disabled = mgr.clone().with_play_ocr(None);
    assert_eq!(
        disabled
            .request_image_subtitles(&second, &pgs, Some(&tools), None)
            .await,
        PictureReadOutcome::Disabled
    );

    // Active HLS session owned by Alice: Bob, nonmatching admin, and dev None
    // are all rejected; only Alice is admitted.
    let sid = mgr
        .start(StartOpts {
            owner: Some("plex:alice".into()),
            ..opts(&over_cap)
        })
        .await
        .unwrap();
    for other in [Some(&bob), Some(&admin), None] {
        assert_eq!(
            mgr.request_image_subtitles(&over_cap, &pgs, Some(&tools), other)
                .await,
            PictureReadOutcome::PlaybackInactive
        );
    }
    assert_eq!(
        mgr.request_image_subtitles(&over_cap, &text_only, Some(&tools), Some(&alice))
            .await,
        PictureReadOutcome::Unavailable
    );
    assert_eq!(
        mgr.request_image_subtitles(&missing, &pgs, Some(&tools), None)
            .await,
        PictureReadOutcome::PlaybackInactive
    );
    mgr.direct_viewer_asked(&missing);
    assert_eq!(
        mgr.request_image_subtitles(&missing, &pgs, Some(&tools), None)
            .await,
        PictureReadOutcome::Unavailable
    );
    assert_eq!(
        mgr.request_image_subtitles(&over_cap, &pgs, None, Some(&alice))
            .await,
        PictureReadOutcome::WorkerUnavailable
    );

    // Explicit request starts once, dedupes a second request, keeps polling
    // pending even above 32 MiB, and cancels when Alice stops playback.
    assert_eq!(
        mgr.request_image_subtitles(&over_cap, &pgs, Some(&tools), Some(&alice))
            .await,
        PictureReadOutcome::Started
    );
    assert_eq!(
        mgr.request_image_subtitles(&over_cap, &pgs, Some(&tools), Some(&alice))
            .await,
        PictureReadOutcome::AlreadyRunning
    );
    assert!(
        mgr.spawn_image_subtitles(&over_cap, &pgs, Some(&tools))
            .await,
        "polling must report pending for an outstanding explicit read above 32 MiB"
    );
    wait_for(|| log.exists()).await;
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    mgr.stop(&sid).await;
    wait_for(|| !mgr.image_subtitles_running(&over_cap)).await;

    // Direct watcher separation and expiry.
    mgr.direct_viewer_asked_by(&over_cap, Some("plex:alice"));
    for other in [Some(&bob), Some(&admin), None] {
        assert_eq!(
            mgr.request_image_subtitles(&over_cap, &pgs, Some(&tools), other)
                .await,
            PictureReadOutcome::PlaybackInactive
        );
    }
    if let Some(stale) =
        std::time::Instant::now().checked_sub(DIRECT_VIEWER_TTL + Duration::from_secs(1))
    {
        mgr.image_asked
            .lock()
            .unwrap()
            .insert((over_cap.clone(), Some("plex:alice".into())), stale);
        assert_eq!(
            mgr.request_image_subtitles(&over_cap, &pgs, Some(&tools), Some(&alice))
                .await,
            PictureReadOutcome::PlaybackInactive
        );
        mgr.direct_viewer_asked_by(&over_cap, Some("plex:alice"));
    }

    // Rejected/zero-cue cache and complete cache without an offered image key
    // must return Unavailable, never Ready.
    let made_from = crate::subcache::source_identity(&over_cap_path)
        .await
        .unwrap();
    let rejected = crate::subs::PreparedTrack {
        key: crate::subs::prepare::image_key(2),
        source: crate::subs::TrackSource::Ocr { index: 2 },
        language: Some("eng".into()),
        title: None,
        forced: true,
        sdh: false,
        sync: crate::subs::SyncVerdict::Rejected {
            reason: "unreadable".into(),
        },
        cues: 0,
        vtt: "WEBVTT\n\n".into(),
    };
    for complete in [false, true] {
        assert!(
            crate::subcache::store_manifest(
                &mgr.subtitle_cache_root(),
                &over_cap_path,
                &crate::subs::Manifest {
                    tracks: vec![rejected.clone()],
                    complete,
                    rule: 0,
                },
                made_from,
            )
            .await
        );
        assert_eq!(
            mgr.request_image_subtitles(&over_cap, &pgs, None, Some(&alice))
                .await,
            PictureReadOutcome::Unavailable,
            "complete={complete}"
        );
    }

    // Matching valid offered cache returns Ready even without OCR tools, while
    // text-only still refuses with Unavailable.
    let cached = crate::subs::PreparedTrack {
        key: crate::subs::prepare::image_key(2),
        source: crate::subs::TrackSource::Ocr { index: 2 },
        language: Some("eng".into()),
        title: None,
        forced: true,
        sdh: false,
        sync: crate::subs::SyncVerdict::Unchecked {
            reason: "test".into(),
        },
        cues: 1,
        vtt: "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHi\n".into(),
    };
    for complete in [false, true] {
        assert!(
            crate::subcache::store_manifest(
                &mgr.subtitle_cache_root(),
                &over_cap_path,
                &crate::subs::Manifest {
                    tracks: vec![cached.clone()],
                    complete,
                    rule: 0,
                },
                made_from,
            )
            .await
        );
        assert_eq!(
            mgr.request_image_subtitles(&over_cap, &pgs, None, Some(&alice))
                .await,
            PictureReadOutcome::Ready,
            "complete={complete}"
        );
    }
    assert_eq!(
        mgr.request_image_subtitles(&over_cap, &text_only, None, Some(&alice))
            .await,
        PictureReadOutcome::Unavailable
    );

    // Retry cooldown and queue cap return busy (for matching active watcher).
    mgr.direct_viewer_asked_by(&second, Some("plex:alice"));
    mgr.note_image_retry(&second);
    assert_eq!(
        mgr.request_image_subtitles(&second, &pgs, Some(&tools), Some(&alice))
            .await,
        PictureReadOutcome::Busy
    );
    mgr.image_retry.lock().unwrap().clear();
    {
        let mut reads = mgr.image_reads.lock().unwrap();
        for i in 0..MAX_IMAGE_READS {
            reads.insert(format!("/busy/{i}.mkv"), Arc::default());
        }
    }
    assert_eq!(
        mgr.request_image_subtitles(&second, &pgs, Some(&tools), Some(&alice))
            .await,
        PictureReadOutcome::Busy
    );
    mgr.image_reads.lock().unwrap().clear();
}

fn text_stream(index: i64) -> TextStream {
    TextStream {
        index,
        language: None,
        title: None,
        forced: false,
        sdh: false,
    }
}

/// The web player asks for the tracks again and again while a title plays.
/// Each question must not read the whole film once more because a stream in
/// it does not convert.
#[tokio::test]
async fn a_direct_play_extraction_that_fails_is_not_started_again() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("movie.mp4");
    std::fs::write(&source, b"source bytes").unwrap();
    let source = source.to_string_lossy().into_owned();
    let (stub, passes) = failing_subtitle_stub(&tmp);
    let mgr = manager_with_stub(&tmp, stub);

    assert!(mgr.spawn_quick_subtitles(&source, vec![text_stream(2)]));
    wait_for(|| !mgr.quick_subtitles_running(&source)).await;
    assert!(!mgr.spawn_quick_subtitles(&source, vec![text_stream(2)]));

    assert_eq!(std::fs::read_to_string(passes).unwrap().lines().count(), 1);
}

#[tokio::test]
async fn a_play_reads_only_the_streams_not_cached_yet() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("movie.mkv");
    std::fs::write(&source, b"source bytes").unwrap();
    let (stub, passes) = failing_subtitle_stub(&tmp);
    let mgr = manager_with_stub(&tmp, stub);
    let cached = crate::subs::embedded::track_from_vtt(
        &text_stream(2),
        "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello\n".into(),
    );
    crate::subcache::merge_manifest(
        &mgr.subtitle_cache_root(),
        &source,
        crate::subs::Manifest {
            tracks: vec![cached],
            complete: false,
            rule: 0,
        },
        crate::subcache::source_identity(&source).await.unwrap(),
    )
    .await;

    let mut o = opts(&source.to_string_lossy());
    o.subtitle_tracks = vec![text_stream(2), text_stream(3)];
    let id = mgr.start(o).await.unwrap();

    wait_for(|| std::fs::read_to_string(&passes).is_ok_and(|s| s.ends_with('\n'))).await;
    let asked = std::fs::read_to_string(&passes).unwrap();
    assert!(asked.contains("0:3") && !asked.contains("0:2"), "{asked}");
    mgr.stop(&id).await;
}

/// A direct-play title's subtitles are read out of the file the viewer is
/// streaming, so the pass may not take the disk: one that reads as fast as
/// it can is stopped. The rate is judged by /proc, so only on Linux, and by
/// what a process reads, as ffmpeg does; some `cat`s splice instead.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_direct_play_extraction_is_held_to_its_read_rate() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("movie.mp4");
    std::fs::write(&source, b"source bytes").unwrap();
    let pidfile = tmp.path().join("pid");
    let greedy = tmp.path().join("greedy.sh");
    let script = format!(
        "#!/bin/sh\necho $$ > '{}'\nexec sha256sum /dev/zero\n",
        pidfile.display()
    );
    std::fs::write(&greedy, script).unwrap();
    std::fs::set_permissions(&greedy, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mgr = manager_with_stub(&tmp, greedy);

    assert!(mgr.spawn_quick_subtitles(&source.to_string_lossy(), vec![text_stream(2)]));

    wait_for(|| {
        let pid = std::fs::read_to_string(&pidfile).unwrap_or_default();
        std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
            .is_ok_and(|stat| stat.contains(") T "))
    })
    .await;
}

#[test]
fn vaapi_hw_decodable_allowlist() {
    for c in ["hevc", "H265", "h264", "AVC", "avc1", " hevc "] {
        assert!(is_vaapi_hw_decodable(c), "{c} must be HW-decodable");
    }
    // AV1/VP9 decode surfaces are unusable by the downstream filters on this
    // iGPU; MPEG-4 part 2 / DivX has no Intel HW decode. All must use SW decode.
    for c in [
        "av1",
        "vp9",
        "mpeg4",
        "msmpeg4v3",
        "mpeg2video",
        "vc1",
        "mjpeg",
        "theora",
        "",
    ] {
        assert!(!is_vaapi_hw_decodable(c), "{c} must NOT be HW-decodable");
    }
}

#[tokio::test]
async fn remux_does_not_charge_cpu_cap_on_cpu_encoder() {
    // No HW encoder → every session resolves to the CPU encoder. A
    // copy-remux must NOT charge the strict cpu cap, so two remuxes run
    // concurrently under max_cpu=1 (they only count against the roomy global
    // cap). Regression for the household "second title 503s" failure.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 1,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        HwEncoder::Cpu,
    );
    let _a = mgr.start(remux_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let _b = mgr
        .start(remux_opts_id("/lib/b.mkv", 8))
        .await
        .expect("a second copy-remux must start despite cpu cap 1");
    assert_eq!(mgr.len().await, 2);
}

#[tokio::test]
async fn video_reencode_charges_cpu_cap_on_cpu_encoder() {
    // A real libx264 VIDEO re-encode DOES load the CPU, so it charges the
    // cpu cap — a second concurrent encode under max_cpu=1 is refused even
    // though the global cap (4) has room.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 1,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        HwEncoder::Cpu,
    );
    let _a = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let err = mgr
        .start(encode_opts_id("/lib/b.mkv", 8))
        .await
        .unwrap_err();
    assert!(
        matches!(err, StartError::Busy(_)),
        "second CPU re-encode past the cpu cap must be Busy"
    );
}

/// Manager with a chosen encoder + caps {total 4, cpu 1} for the CPU-cap
/// accounting matrix.
fn cap_matrix_manager(
    tmp: &tempfile::TempDir,
    encoder: HwEncoder,
    vaapi_hw_decode: bool,
) -> SessionManager {
    SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 1,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        encoder,
    )
    .with_vaapi_hw_decode(vaapi_hw_decode)
}

#[test]
fn full_hw_pipeline_requires_filter_usable_decode_surfaces() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
    let plan = encode_opts_id("/lib/source.mkv", 7).plan;

    assert!(!mgr.uses_full_hw_pipeline(&plan, Some("av1"), None));
    assert!(!mgr.uses_full_hw_pipeline(&plan, Some("vp9"), None));
    assert!(!mgr.uses_full_hw_pipeline(&plan, Some("h264"), Some("High 10")));
    assert!(mgr.uses_full_hw_pipeline(&plan, Some("h264"), Some("High")));
    assert!(mgr.uses_full_hw_pipeline(&plan, Some("hevc"), Some("Main 10")));
}

#[tokio::test]
async fn full_hw_vaapi_reencode_does_not_charge_cpu_cap() {
    // VAAPI with the full-HW pipeline confirmed + an iGPU-decodable source:
    // decode, VPP and encode all run on the GPU, so two concurrent
    // re-encodes must fit under max_cpu=1.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
    let _a = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let _b = mgr
        .start(encode_opts_id("/lib/b.mkv", 8))
        .await
        .expect("full-HW re-encodes must not charge the cpu cap");
    assert_eq!(mgr.limiter().active(), (2, 0));
}

fn dolby_vision_opts(input: &str, media_id: i64, source_codec: &str) -> StartOpts {
    let mut opts = encode_opts_id(input, media_id);
    opts.plan = TranscodePlan::Transcode {
        segment_format: crate::plan::SegmentFormat::MpegTs,
        video: VideoOp::EncodeDolbyVision {
            scale_to_height: Some(1080),
            source_height: Some(1608),
        },
        audio: AudioOp::Copy,
        subtitle: SubtitleOp::None,
        audio_index: 0,
        extra_audio: Vec::new(),
        alt_audio: Vec::new(),
        reason: "test".into(),
    };
    opts.source_codec = Some(source_codec.into());
    opts
}

#[tokio::test]
async fn full_hw_dolby_vision_does_not_charge_cpu_cap() {
    // Two household members on 4K Dolby Vision titles at once: on the GPU
    // route neither touches the CPU, so both must start under max_cpu=1
    // (on the software route the second one got 503 transcoder_busy).
    let tmp = tempfile::tempdir().unwrap();
    let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
    let _a = mgr
        .start(dolby_vision_opts("/lib/polar.mkv", 576, "hevc"))
        .await
        .unwrap();
    let _b = mgr
        .start(dolby_vision_opts("/lib/arcane.mkv", 649, "hevc"))
        .await
        .expect("full-HW Dolby Vision must not charge the cpu cap");
    assert_eq!(mgr.limiter().active(), (2, 0));
}

#[tokio::test]
async fn software_dolby_vision_still_charges_cpu_cap() {
    // No full-HW probe: DV falls back to CPU decode + libx264, real CPU load.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, false);
    let _a = mgr
        .start(dolby_vision_opts("/lib/polar.mkv", 576, "hevc"))
        .await
        .unwrap();
    let err = mgr
        .start(dolby_vision_opts("/lib/arcane.mkv", 649, "hevc"))
        .await
        .expect_err("software DV holds the only cpu slot");
    assert!(matches!(err, StartError::Busy(Busy { cpu_cap: true })));
}

#[tokio::test]
async fn vaapi_encode_with_software_decode_charges_cpu_cap() {
    // Same VAAPI encoder, but the SOURCE codec (mpeg4) has no iGPU decode:
    // the session software-decodes (and would software-tonemap/scale), so
    // it must be charged as CPU work even though -c:v is h264_vaapi.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
    let sw_opts = |path: &str, id: i64| StartOpts {
        source_codec: Some("mpeg4".into()),
        source_profile: None,
        source_odd_size: false,
        source_hdr: false,
        ..encode_opts_id(path, id)
    };
    let _a = mgr.start(sw_opts("/lib/a.avi", 7)).await.unwrap();
    assert_eq!(mgr.limiter().active(), (1, 1), "sw-decode charges cpu");
    let err = mgr.start(sw_opts("/lib/b.avi", 8)).await.unwrap_err();
    assert!(
        matches!(err, StartError::Busy(Busy { cpu_cap: true })),
        "second software-decode re-encode must hit the cpu cap, got {err:?}"
    );
}

#[tokio::test]
async fn vaapi_without_full_hw_probe_charges_cpu_cap() {
    // Full-HW probe failed (vaapi_hw_decode=false): every VAAPI re-encode
    // runs the software-decode path and must charge the CPU cap.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, false);
    let _a = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
    assert_eq!(mgr.limiter().active(), (1, 1));
    let err = mgr
        .start(encode_opts_id("/lib/b.mkv", 8))
        .await
        .unwrap_err();
    assert!(matches!(err, StartError::Busy(Busy { cpu_cap: true })));
}

#[tokio::test]
async fn non_vaapi_hw_encoder_reencode_charges_cpu_cap() {
    // VideoToolbox/NVENC/QSV all software-decode and CPU-filter in this
    // pipeline; only the final encode is offloaded. They charge the cap.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = cap_matrix_manager(&tmp, HwEncoder::VideoToolbox, false);
    let _a = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let err = mgr
        .start(encode_opts_id("/lib/b.mkv", 8))
        .await
        .unwrap_err();
    assert!(matches!(err, StartError::Busy(Busy { cpu_cap: true })));
}

#[tokio::test]
async fn remux_never_charges_cpu_cap_regardless_of_pipeline() {
    // A copy-remux does no encode work anywhere; it must stay off the CPU
    // cap on every encoder/pipeline combination.
    for (encoder, full_hw) in [
        (HwEncoder::Cpu, false),
        (HwEncoder::Vaapi, true),
        (HwEncoder::Vaapi, false),
        (HwEncoder::VideoToolbox, false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, encoder, full_hw);
        let _a = mgr.start(remux_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let _b = mgr
            .start(remux_opts_id("/lib/b.mkv", 8))
            .await
            .unwrap_or_else(|e| panic!("remux must not charge cpu ({encoder:?}): {e:?}"));
        assert_eq!(mgr.limiter().active(), (2, 0), "{encoder:?}");
    }
}

#[tokio::test]
async fn stop_is_idempotent_and_frees_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 1,
            max_cpu: 1,
        }),
        write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
        tmp.path().join("s"),
        HwEncoder::VideoToolbox,
    );
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    mgr.stop(&id).await;
    mgr.stop(&id).await; // second stop is a no-op
    // The slot is free again: a new session can start.
    let id2 = mgr.start(opts("/lib/c.mkv")).await.unwrap();
    assert_eq!(mgr.len().await, 1);
    mgr.stop(&id2).await;
}

#[test]
fn safe_segment_name_whitelist() {
    assert!(is_safe_segment_name("seg_00000.ts"));
    assert!(is_safe_segment_name("index.m3u8"));
    assert!(!is_safe_segment_name(""));
    assert!(!is_safe_segment_name("."));
    assert!(!is_safe_segment_name(".."));
    assert!(!is_safe_segment_name("../secret"));
    assert!(!is_safe_segment_name("a/b"));
    assert!(!is_safe_segment_name("a\\b"));
    assert!(!is_safe_segment_name("/etc/passwd"));
}

#[tokio::test]
async fn asset_path_resolves_segment_and_blocks_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();

    // A safe segment name resolves inside the session dir.
    let seg = mgr.asset_path(&id, "seg_00000.ts").await.unwrap();
    assert!(seg.ends_with("seg_00000.ts"));
    let dir = mgr.manifest_path(&id).await.unwrap();
    let dir = dir.parent().unwrap();
    assert!(
        seg.starts_with(dir),
        "segment must live under the session dir"
    );

    // Traversal attempts are rejected.
    assert!(mgr.asset_path(&id, "../../etc/passwd").await.is_none());
    assert!(mgr.asset_path(&id, "a/b.ts").await.is_none());
    // Unknown session → None even for a safe name.
    assert!(mgr.asset_path("tx:nope", "seg_00000.ts").await.is_none());

    mgr.stop(&id).await;
}

#[tokio::test]
async fn manager_uses_resolved_encoder_for_ffmpeg_args() {
    // A manager built with a forced encoder must launch ffmpeg with THAT
    // encoder's -c:v, not whatever TRANSCODER_HW_ENCODER says. We assert on
    // the arg vector the manager would build for an encode plan.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = SessionManager::new(
        Limiter::new(Caps {
            max_total: 4,
            max_cpu: 4,
        }),
        "ffmpeg".into(),
        tmp.path().join("s"),
        HwEncoder::Cpu,
    );
    assert_eq!(mgr.encoder(), HwEncoder::Cpu);
    let plan = TranscodePlan::Transcode {
        segment_format: crate::plan::SegmentFormat::MpegTs,
        video: VideoOp::EncodeH264 {
            scale_to_height: None,
            tone_map: false,
            burn_subtitle_index: None,
            source_height: None,
        },
        audio: AudioOp::Copy,
        subtitle: SubtitleOp::None,
        audio_index: 0,
        extra_audio: Vec::new(),
        alt_audio: Vec::new(),
        reason: "test".into(),
    };
    let args = crate::args::ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, mgr.encoder());
    let j = args.join(" ");
    assert!(
        j.contains("-c:v libx264"),
        "resolved CPU encoder must drive ffmpeg: {j}"
    );

    // is_cpu cap keying reflects the resolved encoder.
    assert!(mgr.encoder().is_cpu());
}

#[tokio::test]
async fn supervisor_tears_down_after_restart_cap_on_crashing_ffmpeg() {
    let tmp = tempfile::tempdir().unwrap();
    // A stub that always exits 1: the supervisor restarts up to the cap,
    // then reaps the session.
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "crash"));
    let _id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
    // After MAX_RESTARTS quick backoffs (~100+200+400ms) the supervisor
    // removes the session. Poll generously.
    for _ in 0..2000 {
        if mgr.is_empty().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        mgr.is_empty().await,
        "crashing ffmpeg must be reaped after the restart cap"
    );
}

// ── Opt-in HEVC/AV1 re-encode (VideoOp::Encode, fMP4) ───────────────────

fn hevc_plan(tone_map: bool) -> TranscodePlan {
    TranscodePlan::Transcode {
        segment_format: crate::plan::SegmentFormat::Fmp4,
        video: VideoOp::Encode {
            codec: crate::plan::VideoCodec::Hevc,
            scale_to_height: Some(1080),
            tone_map,
            burn_subtitle_index: None,
            source_height: Some(2160),
        },
        audio: AudioOp::EncodeAac { bitrate_kbps: 192 },
        subtitle: SubtitleOp::None,
        audio_index: 0,
        extra_audio: Vec::new(),
        alt_audio: Vec::new(),
        reason: "test".into(),
    }
}

fn hevc_opts_id(input: &str, media_id: i64) -> StartOpts {
    StartOpts {
        plan: hevc_plan(false),
        duration_secs: Some(600),
        ..encode_opts_id(input, media_id)
    }
}

#[test]
fn reencode_policy_defaults_to_h264_only_and_is_settable() {
    let tmp = tempfile::tempdir().unwrap();
    let mut mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
    assert!(mgr.reencode_policy().codecs.is_empty());
    mgr.set_reencode_policy(crate::plan::ReencodePolicy {
        codecs: vec![crate::plan::VideoCodec::Hevc],
    });
    assert_eq!(
        mgr.reencode_policy().codecs,
        vec![crate::plan::VideoCodec::Hevc]
    );
    // Clones (the manager is shared by cloning) see the same policy.
    assert_eq!(mgr.clone().reencode_policy(), mgr.reencode_policy());
}

#[test]
fn hevc_reencode_rides_the_full_hw_pipeline_like_h264() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
    for (plan, label) in [(hevc_plan(false), "plain"), (hevc_plan(true), "tone-map")] {
        assert!(
            mgr.uses_full_hw_pipeline(&plan, Some("hevc"), Some("Main 10")),
            "{label}"
        );
        assert!(
            mgr.uses_full_hw_pipeline(&plan, Some("h264"), Some("High")),
            "{label}"
        );
        assert!(
            !mgr.uses_full_hw_pipeline(&plan, Some("h264"), Some("High 10")),
            "{label}: no fixed-function 10-bit AVC decode"
        );
        assert!(
            !mgr.uses_full_hw_pipeline(&plan, Some("mpeg4"), None),
            "{label}: undecodable source"
        );
    }
    // AV1/VP9 SOURCE: never full-HW, exactly as for an H.264 re-encode.
    assert!(!mgr.uses_full_hw_pipeline(&hevc_plan(false), Some("av1"), None));
    assert!(!mgr.uses_full_hw_pipeline(&hevc_plan(true), Some("vp9"), None));
    // The answer is the H.264 plan's answer for every source.
    let h264_plan = encode_opts_id("/lib/source.mkv", 7).plan;
    for (codec, profile) in [
        (Some("hevc"), Some("Main 10")),
        (Some("h264"), Some("High")),
        (Some("h264"), Some("High 10")),
        (Some("av1"), None),
        (Some("mpeg4"), None),
        (None, None),
    ] {
        assert_eq!(
            mgr.uses_full_hw_pipeline(&hevc_plan(false), codec, profile),
            mgr.uses_full_hw_pipeline(&h264_plan, codec, profile),
            "{codec:?} {profile:?}"
        );
    }
    // Probe failed or another family: never.
    let off = cap_matrix_manager(&tmp, HwEncoder::Vaapi, false);
    assert!(!off.uses_full_hw_pipeline(&hevc_plan(false), Some("hevc"), None));
    let cpu = cap_matrix_manager(&tmp, HwEncoder::Cpu, true);
    assert!(!cpu.uses_full_hw_pipeline(&hevc_plan(false), Some("hevc"), None));
}

#[tokio::test]
async fn hevc_reencode_charges_the_cpu_cap_like_any_reencode() {
    // CPU family (libx265): real CPU work, one slot.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = cap_matrix_manager(&tmp, HwEncoder::Cpu, false);
    let _a = mgr.start(hevc_opts_id("/lib/a.mkv", 7)).await.unwrap();
    assert_eq!(mgr.limiter().active(), (1, 1));
    let err = mgr
        .start(hevc_opts_id("/lib/b.mkv", 8))
        .await
        .expect_err("an HEVC re-encode holds the only cpu slot");
    assert!(matches!(err, StartError::Busy(Busy { cpu_cap: true })));

    // Full-HW VAAPI (hevc_vaapi): no CPU charge, both fit under max_cpu=1.
    let tmp = tempfile::tempdir().unwrap();
    let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
    let _a = mgr.start(hevc_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let _b = mgr.start(hevc_opts_id("/lib/b.mkv", 8)).await.unwrap();
    assert_eq!(mgr.limiter().active(), (2, 0));
}

#[tokio::test]
async fn hevc_session_spawns_fmp4_argv_and_seeks_on_the_grid() {
    let tmp = tempfile::tempdir().unwrap();
    // manager_with_stub resolves the VideoToolbox family.
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(hevc_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let dir = mgr
        .manifest_path(&id)
        .await
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let args = wait_for_args(&dir.join("args.txt"), |a| a.iter().any(|s| s == "-c:v"))
        .await
        .join("\n");
    assert!(args.contains("-c:v\nhevc_videotoolbox\n"), "{args}");
    assert!(args.contains("-tag:v\nhvc1\n"), "{args}");
    assert!(
        args.contains("-hls_segment_type\nfmp4\n-hls_fmp4_init_filename\ninit.mp4\n"),
        "{args}"
    );
    assert!(args.contains("/seg_%05d.m4s\n"), "{args}");
    assert!(!args.contains("-start_number"), "fresh session: {args}");

    // A seek re-spawns on the synthesized manifest's 2 s grid, still fMP4.
    std::fs::remove_file(dir.join("args.txt")).unwrap();
    assert!(mgr.seek(&id, 125).await);
    let args = wait_for_args(&dir.join("args.txt"), |a| {
        a.iter().any(|s| s == "-start_number")
    })
    .await;
    let after = |flag: &str| args[args.iter().position(|s| s == flag).unwrap() + 1].clone();
    assert_eq!(after("-ss"), "124", "{args:?}");
    assert_eq!(after("-start_number"), "62", "{args:?}");
    assert_eq!(after("-c:v"), "hevc_videotoolbox", "{args:?}");
    assert_eq!(after("-hls_segment_type"), "fmp4", "{args:?}");
    assert_eq!(after("-hls_fmp4_init_filename"), "init.mp4", "{args:?}");
    mgr.stop(&id).await;
}

#[tokio::test]
async fn hevc_reencode_gets_a_uniform_fmp4_vod_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr
        .start(StartOpts {
            duration_secs: Some(601),
            ..hevc_opts_id("/lib/a.mkv", 7)
        })
        .await
        .unwrap();
    let m = mgr
        .vod_manifest(&id)
        .await
        .expect("an HEVC re-encode forces keyframes, so it synthesizes");
    assert!(
        m.starts_with(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
                 #EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"init.mp4\"\n\
                 #EXTINF:2.000000,\nseg_00000.m4s\n"
        ),
        "{m}"
    );
    // ceil(601 / 2) uniform segments, the last one carrying the remainder.
    assert_eq!(m.matches("#EXTINF:").count(), 301);
    assert!(
        m.ends_with("#EXTINF:1.000000,\nseg_00300.m4s\n#EXT-X-ENDLIST\n"),
        "{m}"
    );
    assert!(!m.contains(".ts"), "{m}");
    mgr.stop(&id).await;
}

#[tokio::test]
async fn hevc_crash_respawn_appends_to_the_fmp4_timeline() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr.start(hevc_opts_id("/lib/a.mkv", 7)).await.unwrap();
    let dir = mgr
        .manifest_path(&id)
        .await
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    wait_for(|| dir.join("args.txt").exists()).await;
    std::fs::remove_file(dir.join("args.txt")).unwrap();
    let mut listed = String::from("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n");
    std::fs::write(dir.join("init.mp4"), b"init").unwrap();
    for i in 10..16u64 {
        std::fs::write(dir.join(format!("seg_{i:05}.m4s")), b"seg").unwrap();
        if i < 15 {
            listed.push_str(&format!("#EXTINF:2.0,\nseg_{i:05}.m4s\n"));
        }
    }
    std::fs::write(dir.join("index.m3u8"), listed).unwrap();

    let Respawn::Ok(mut child) = mgr.respawn(&id, RespawnMode::Crash).await else {
        panic!("crash respawn failed")
    };
    for i in 10..15 {
        assert!(
            dir.join(format!("seg_{i:05}.m4s")).exists(),
            "finished fMP4 segment {i} must survive"
        );
    }
    assert!(
        !dir.join("seg_00015.m4s").exists(),
        "the half-written segment is re-encoded"
    );
    assert!(
        dir.join("init.mp4").exists(),
        "the init segment the surviving segments need stays"
    );
    let args = wait_for_args(&dir.join("args.txt"), |a| {
        a.iter().any(|s| s == "-start_number")
    })
    .await
    .join("\n");
    assert!(args.contains("-start_number\n10\n"), "{args}");
    assert!(args.contains("append_list"), "{args}");
    assert!(args.contains("-hls_segment_type\nfmp4\n"), "{args}");
    assert!(args.contains("-c:v\nhevc_videotoolbox\n"), "{args}");
    // The next segment (15) is 15 segments past this session's first
    // (0, spawned at 0 s): the new child resumes at 30 s.
    assert!(args.contains("-ss\n30\n"), "{args}");
    assert_eq!(mgr.sessions.lock().await[&id].crash_junctions, vec![15]);
    // The synthesized native manifest marks the seam before segment 15.
    let m = mgr.vod_manifest(&id).await.unwrap();
    assert!(
        m.contains("seg_00014.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:2.000000,\nseg_00015.m4s\n"),
        "{m}"
    );
    kill_child(&mut child, &id).await;
    mgr.stop(&id).await;
}

#[tokio::test]
async fn trickplay_master_omits_variant_without_a_native_vod_playlist() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let id = mgr
        .start(StartOpts {
            duration_secs: Some(600),
            ..encode_opts_id("/lib/h264.mkv", 8)
        })
        .await
        .unwrap();

    assert!(mgr.vod_manifest(&id).await.is_some());
    assert!(mgr.trickplay_master(&id).await.is_some());
    mgr.sessions.lock().await.get_mut(&id).unwrap().on_grid = false;
    assert!(mgr.vod_manifest(&id).await.is_none());
    assert!(mgr.trickplay_master(&id).await.is_none());

    mgr.stop(&id).await;
}

#[tokio::test]
async fn masters_declare_codecs_for_hevc_and_stay_silent_for_h264() {
    let tmp = tempfile::tempdir().unwrap();
    let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
    let tracks = vec![
        audio_track(Some("eng"), None),
        audio_track(Some("spa"), None),
    ];
    let with_alt = |mut plan: TranscodePlan| {
        if let TranscodePlan::Transcode { alt_audio, .. } = &mut plan {
            alt_audio.push((1, AudioOp::EncodeAac { bitrate_kbps: 192 }));
        }
        plan
    };

    let hevc = mgr
        .start(StartOpts {
            plan: with_alt(hevc_plan(false)),
            audio_tracks: tracks.clone(),
            source_avg_kbps: Some(5_000),
            ..hevc_opts_id("/lib/hevc.mkv", 7)
        })
        .await
        .unwrap();
    // Scaled to 1080p: level 4.1, plus the AAC every audio slot delivers.
    let codecs = "CODECS=\"hvc1.1.6.L123.90,mp4a.40.2\"";
    let trick = mgr.trickplay_master(&hevc).await.unwrap();
    assert!(
        trick.contains(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH=5000000,{codecs}\nmedia.m3u8\n"
        )),
        "{trick}"
    );
    assert!(
        trick.contains("#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=120000,URI=\"iframe.m3u8\"\n"),
        "the I-frame rendition line is untouched: {trick}"
    );
    let web = mgr.web_master(&hevc).await.unwrap();
    assert!(
        web.ends_with(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH=5000000,AUDIO=\"aud\",{codecs}\nindex.m3u8\n"
        )),
        "{web}"
    );

    let h264 = mgr
        .start(StartOpts {
            plan: with_alt(encode_opts_id("/lib/h264.mkv", 8).plan),
            audio_tracks: tracks,
            source_avg_kbps: Some(5_000),
            duration_secs: Some(600),
            ..encode_opts_id("/lib/h264.mkv", 8)
        })
        .await
        .unwrap();
    for master in [
        mgr.trickplay_master(&h264).await.unwrap(),
        mgr.web_master(&h264).await.unwrap(),
    ] {
        assert!(!master.contains("CODECS"), "H.264 master changed: {master}");
    }
    assert_eq!(
        mgr.web_master(&h264).await.unwrap(),
        crate::trickplay::audio_master(5_000_000, &{
            let guard = mgr.sessions.lock().await;
            guard[&h264].web_audio_renditions()
        })
    );
    mgr.stop(&hevc).await;
    mgr.stop(&h264).await;
}
