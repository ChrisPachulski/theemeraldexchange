//! What a tuner launch is made of, without launching anything. The real
//! encoder is exercised in `tuner::live_tests`.

use super::*;

fn video(codec: VideoCodec, height: u32, fps: (u32, u32), interlaced: bool) -> VideoInfo {
    VideoInfo {
        codec,
        width: 1920,
        height,
        fps,
        interlaced,
        idr: codec == VideoCodec::H264,
    }
}

fn recipe(v: VideoInfo, channels: u8) -> Recipe {
    Recipe {
        info: StreamInfo {
            video: Some(v),
            audio: Some(AudioInfo {
                codec: AudioCodec::Ac3,
                channels,
            }),
        },
        audio: Audio::Aac,
        rung: Rung::Full,
        threads: 4,
        max_height: 1080,
        doubles_captions: false,
    }
}

const HD_I: VideoInfo = VideoInfo {
    codec: VideoCodec::Mpeg2,
    width: 1920,
    height: 1080,
    fps: (30000, 1001),
    interlaced: true,
    idr: false,
};

fn after(a: &[String], flag: &str) -> Option<String> {
    let i = a.iter().position(|x| x == flag)?;
    a.get(i + 1).cloned()
}

#[test]
fn the_tuner_argv_is_exact() {
    let expected = "-hide_banner -loglevel info -nostats -protocol_whitelist file,pipe \
        -fflags +discardcorrupt+genpts -dts_delta_threshold 1 -probesize 1000000 \
        -analyzeduration 40000 -fpsprobesize 0 -f mpegts -i pipe:0 -map 0:v:0 -map 0:a:0? \
        -vf bwdif=mode=send_field:deint=interlaced,scale=-2:min(1080\\,ih):flags=bilinear,format=yuv420p \
        -fps_mode vfr -c:v libx264 -preset superfast -tune zerolatency -a53cc 1 -crf 22 \
        -maxrate 12000k -bufsize 18000k -g 240 -sc_threshold 0 -force_key_frames \
        expr:gte(t,if(lt(n_forced,21),n_forced*0.1,if(lt(n_forced,36),2+(n_forced-20)*0.2,if(lt(n_forced,46),5+(n_forced-35)*0.3,if(lt(n_forced,56),8+(n_forced-45)*0.5,n_forced-42))))) \
        -threads 4 -c:a aac -b:a 384k \
        -af aresample=async=1:min_hard_comp=0.020:first_pts=0,aformat=channel_layouts=5.1 \
        -avoid_negative_ts make_zero -max_muxing_queue_size 1024 -f hls -hls_time 0.05 \
        -hls_list_size 60 -hls_flags delete_segments+omit_endlist \
        -hls_segment_filename seg_%05d.ts /x/index.m3u8";
    let expected: Vec<&str> = expected.split_whitespace().collect();
    assert_eq!(recipe(HD_I, 6).args("/x/index.m3u8", false), expected);

    // An in-place relaunch continues the playlist behind a discontinuity.
    let again = recipe(HD_I, 6).args("/x/index.m3u8", true);
    assert_eq!(
        after(&again, "-hls_flags").unwrap(),
        "delete_segments+append_list+omit_endlist+discont_start"
    );
}

#[test]
fn every_format_keeps_its_own_rate_and_only_progressive_h264_is_copied() {
    // Two frames for an interlaced one; a progressive stream is left alone.
    let made = |h, fps, i| {
        let a = recipe(video(VideoCodec::Mpeg2, h, fps, i), 2).args("m", false);
        let gop: u32 = after(&a, "-g").unwrap().parse().unwrap();
        (after(&a, "-vf").unwrap().contains("bwdif"), gop / 4)
    };
    assert_eq!(made(1080, (30000, 1001), true), (true, 60));
    assert_eq!(made(480, (30000, 1001), true), (true, 60));
    assert_eq!(made(1080, (24000, 1001), true), (true, 60));
    assert_eq!(made(576, (25, 1), true), (true, 50));
    assert_eq!(made(720, (60000, 1001), false), (false, 60));
    assert_eq!(made(1080, (30000, 1001), false), (false, 30));

    let h264 = |i, idr, h| {
        let v = VideoInfo {
            idr,
            ..video(VideoCodec::H264, h, (30000, 1001), i)
        };
        let mut r = recipe(v, 6);
        r.max_height = 1080;
        after(&r.args("m", false), "-c:v").unwrap()
    };
    assert_eq!(h264(true, true, 1080), "libx264", "interlaced");
    assert_eq!(h264(false, false, 1080), "libx264", "no IDR to cut at");
    assert_eq!(h264(false, true, 2160), "libx264", "too tall");
    assert_eq!(h264(false, true, 720), "copy");
}

#[test]
fn sound_keeps_its_channels_and_ac3_goes_through_only_where_it_plays() {
    let args = |channels, audio| {
        let mut r = recipe(HD_I, channels);
        r.audio = audio;
        r.args("m", false)
    };
    let layout = |channels| after(&args(channels, Audio::Aac), "-af").unwrap();
    assert!(layout(6).ends_with("channel_layouts=5.1"));
    assert!(layout(2).ends_with("channel_layouts=stereo"));
    assert!(layout(1).ends_with("channel_layouts=stereo"));
    assert_eq!(after(&args(6, Audio::Ac3), "-c:a").unwrap(), "copy");
    assert_eq!(after(&args(6, Audio::Ac3), "-af"), None);
    assert_eq!(
        after(&args(6, Audio::Ac3), "-analyzeduration").unwrap(),
        "200000"
    );
    let mut r = recipe(HD_I, 2);
    r.audio = Audio::Ac3;
    r.info.audio = Some(AudioInfo {
        codec: AudioCodec::Aac,
        channels: 0,
    });
    assert_eq!(after(&r.args("m", false), "-c:a").unwrap(), "aac");
}

#[test]
fn a_launch_covers_less_sound_but_not_more_nor_another_picture() {
    let with = |v, c| recipe(v, c).info;
    let surround = recipe(HD_I, 6);
    assert!(
        surround.covers(&with(HD_I, 2)),
        "a stereo advert inside 5.1"
    );
    assert!(!recipe(HD_I, 2).covers(&with(HD_I, 6)));
    assert!(!surround.covers(&with(
        video(VideoCodec::Mpeg2, 720, (60000, 1001), false),
        6
    )));
    let mut through = recipe(HD_I, 2);
    through.audio = Audio::Ac3;
    assert!(through.covers(&with(HD_I, 6)), "a copy does not care");
    // Not every random access point of H.264 is an IDR.
    let v = video(VideoCodec::H264, 1080, (30000, 1001), true);
    assert!(recipe(v, 6).covers(&with(VideoInfo { idr: false, ..v }, 6)));
}

/// Linux and macOS both have a load average for the budget; only its being
/// there is checked, what it is depends on the machine.
#[test]
fn the_load_is_read_on_this_machine() {
    assert!(load().is_some_and(|load| load.is_finite() && load >= 0.0));
}

#[test]
fn the_cpu_budget_picks_the_picture() {
    let pick = |cores, h| Rung::pick(cores, h, Rung::Full);
    assert_eq!(pick(4.0, 1080), Rung::Full);
    assert_eq!(pick(2.8, 1080), Rung::Reduced);
    assert_eq!(pick(2.0, 720), Rung::Full, "it is no larger than 720");
    // The iptv container's default quota.
    assert_eq!(pick(1.5, 1080), Rung::Least);
    assert_eq!(pick(1.5, 480), Rung::Full, "SD is cheap");
    assert_eq!(pick(0.1, 1080), Rung::Least);
    // What could not keep up lately is not tried again.
    assert_eq!(Rung::pick(4.0, 1080, Rung::Reduced), Rung::Reduced);

    // Measured: what is idle, and what the encoder it replaces was using.
    assert_eq!(measured_budget(4.0, 1.5, 1.0, 1), 2.5);
    assert_eq!(measured_budget(4.0, 1.5, 0.0, 1), 1.5);
    // The other viewer's encoder keeps its core.
    assert_eq!(measured_budget(6.0, 3.0, 2.0, 2), 4.0);
    assert_eq!(measured_budget(3.0, 9.0, 2.0, 2), 2.0);
    assert_eq!(measured_budget(1.5, 5.0, 0.0, 1), 1.5);
    assert_eq!(measured_budget(4.0, 0.0, 0.0, 1), 0.5);
    // Nothing measured yet: the quota, less when the machine is busy.
    assert_eq!(budget(6.0, 3.0, Some(1.0), 1), 3.0);
    assert_eq!(budget(6.0, 6.0, Some(5.0), 1), 3.0, "2 of the 5 are ours");
    assert_eq!(budget(6.0, 6.0, None, 1), 6.0);
    assert_eq!(budget(6.0, 6.0, None, 2), 3.0);
    assert_eq!(budget(4.0, 4.0, Some(40.0), 1), 1.0);

    let mut r = recipe(HD_I, 6);
    r.rung = Rung::Reduced;
    let a = r.args("m", false);
    assert!(after(&a, "-vf").unwrap().contains("min(720\\,ih)"));
    assert!(after(&a, "-vf").unwrap().contains("send_field"));
    assert_eq!(after(&a, "-maxrate").unwrap(), "8000k");
    r.max_height = 540;
    assert!(
        after(&r.args("m", false), "-vf")
            .unwrap()
            .contains("min(540")
    );
}

#[test]
fn the_cpu_meter_reads_what_linux_writes() {
    let stat = "cpu  100 5 50 7000 30 1 2 3 0 0\ncpu0 1 2 3 4 5 6 7 8 0 0\n";
    assert_eq!(idle_ticks(stat), Some(7030));
    assert_eq!(idle_ticks("nonsense"), None);
    let p = "42 (ff (m) peg) S 1 42 42 0 -1 4194304 500 0 0 0 250 17 0 0 20 0 9 0 1 2 3";
    assert_eq!(process_ticks(p), Some(267));
}

#[test]
fn an_older_ffmpeg_is_told_to_send_captions_once() {
    for (v, doubled) in [
        ("ffmpeg version 5.1.7-0+deb12u1 Copyright", true),
        ("ffmpeg version 6.0 Copyright", true),
        ("ffmpeg version n5.1.7 Copyright", true),
        ("ffmpeg version 6.1.1-3ubuntu5 Copyright", false),
        ("ffmpeg version 7.1.2-0+deb13u1 Copyright", false),
        ("ffmpeg version N-118000-gabcdef Copyright", false),
        ("", false),
    ] {
        assert_eq!(doubles_captions(v), doubled, "{v}");
    }
    let mut r = recipe(HD_I, 6);
    r.doubles_captions = true;
    assert!(
        after(&r.args("m", false), "-vf")
            .unwrap()
            .contains("type=A53_CC")
    );
    r.info.video = Some(video(VideoCodec::Mpeg2, 720, (60000, 1001), false));
    assert!(
        !after(&r.args("m", false), "-vf")
            .unwrap()
            .contains("A53_CC")
    );
}

#[test]
fn the_status_says_when_the_cpu_limits_the_picture_and_what_changes_it() {
    let ch: crate::tuner::TunerChannel = crate::tuner::hub::tests::channel("http://127.0.0.1:9/x");
    let hub = Hub::new(ch, Default::default());
    let seen = |rung, v, pinned| {
        let mut r = recipe(v, 6);
        r.rung = rung;
        let p = Picture::of(&hub, &r, pinned);
        (
            p.source_height,
            p.height,
            p.reduced_for_cpu,
            p.change_with.len(),
        )
    };
    let hd720 = video(VideoCodec::Mpeg2, 720, (60000, 1001), false);
    assert_eq!(seen(Rung::Full, HD_I, false), (1080, 1080, false, 0));
    assert_eq!(seen(Rung::Reduced, HD_I, false), (1080, 720, true, 2));
    assert_eq!(seen(Rung::Full, hd720, false), (720, 720, false, 0));
    assert_eq!(seen(Rung::Reduced, hd720, false), (720, 720, false, 0));
    assert_eq!(seen(Rung::Least, hd720, false), (720, 720, true, 2));
    assert_eq!(seen(Rung::Full, HD_I, true), (1080, 1080, false, 0));
}

/// The rule behind [`KEYFRAMES`]: what follows is ready before the player runs
/// out, for media that comes in real time.
#[test]
fn segments_never_outgrow_what_a_player_has_in_hand() {
    let end = |n: u32| {
        let n = n as f64;
        match n as u32 {
            0..21 => n * 0.1,
            21..36 => 2.0 + (n - 20.0) * 0.2,
            36..46 => 5.0 + (n - 35.0) * 0.3,
            46..56 => 8.0 + (n - 45.0) * 0.5,
            _ => n - 42.0,
        }
    };
    const SHOWN_AFTER: f64 = 0.07;
    const SLOWER: f64 = 0.07;
    for n in 2..80 {
        let len = end(n) - end(n - 1);
        assert!(len > 0.0 && len <= 1.0001, "{n}: {len}");
        let cushion = end(1) + SHOWN_AFTER + SLOWER * end(n - 1);
        assert!(
            len <= cushion + 1e-9,
            "segment {n}: {len} s, {cushion} s in hand"
        );
    }
}

/// Every outcome a tuner encoder can end with is one the table accepts.
#[tokio::test]
async fn every_outcome_can_be_stored() {
    let (db, _dir) = crate::catalog::tests::pool().await;
    for o in ["stop", "stall", "too_slow", "format", "eof", "error"] {
        let run = history::Run {
            outcome: recorded(o),
            provider_sent: "video",
            ..Default::default()
        };
        run.write(&db).await.unwrap_or_else(|e| panic!("{o}: {e}"));
    }
    let kept: Vec<String> = sqlx::query_scalar("SELECT outcome FROM remux_runs ORDER BY id")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(
        kept,
        ["stop", "stall", "reencode", "reencode", "eof", "error"]
    );
}
