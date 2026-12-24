//! Real-ffmpeg coverage for multi-track subtitle delivery, gated behind
//! `requires-ffmpeg` like `real_ffmpeg.rs` (and skipped when the tools are
//! absent). The hermetic suites prove the state machine against a stub; these
//! prove that the argv really yields every text stream of a real Matroska
//! file, with the right cues.
//!
//! `cargo test -p transcoder --features requires-ffmpeg --test subs_real_ffmpeg`
//!
//! The `measure_*` tests are `#[ignore]`d: they build a gigabyte-sized file
//! and print timings. Run them with `-- --ignored --nocapture --test-threads 1`.

#![cfg(feature = "requires-ffmpeg")]

mod subs_fixture;

use std::path::Path;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;
use transcoder::concurrency::{Caps, Limiter};
use transcoder::session::PlayOcr;
use transcoder::subs::vtt;
use transcoder::{AppState, build_router};

const NATIVE_UA: &str = "AppleCoreMedia/1.0.0.21K79 (Apple TV; U; CPU OS 17_1)";

/// The image reader when tesseract is installed here, otherwise none.
fn tools() -> transcoder::subs::prepare::Tools {
    let installed = std::process::Command::new("tesseract")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    transcoder::subs::prepare::Tools {
        ocr: installed.then(|| transcoder::subs::ocr::OcrTools {
            ffmpeg_bin: subs_fixture::ffmpeg_bin(),
            tesseract_bin: Some("tesseract".into()),
            threads: 2,
            background: None,
        }),
        speech: None,
    }
}

/// Picture subtitles are read as in production, without the waits: the tests
/// are the load.
fn state(scratch: &Path) -> AppState {
    state_reading(
        scratch,
        Some(PlayOcr {
            bytes_per_sec: 50_000_000,
            quiet: Duration::ZERO,
            max_load: f64::INFINITY,
        }),
    )
}

fn state_reading(scratch: &Path, play_ocr: Option<PlayOcr>) -> AppState {
    let sessions = transcoder::session::SessionManager::new(
        Limiter::new(Caps {
            max_total: 2,
            max_cpu: 2,
        }),
        subs_fixture::ffmpeg_bin(),
        scratch.to_path_buf(),
        transcoder::args::HwEncoder::Cpu,
    )
    .with_play_ocr(play_ocr);
    AppState {
        sessions,
        principal_mode: media_core::config::PrincipalMode::Off,
        internal_principal_secret: None,
        langid: transcoder::langid::LangId::default(),
        subtext: transcoder::subtext::Subtext::new(&subs_fixture::ffmpeg_bin(), f64::INFINITY),
        subtitle_tools: tools(),
    }
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    native: bool,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(uri);
    if native {
        req = req.header("user-agent", NATIVE_UA);
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// A grant that makes the transcoder re-encode (the probe says MPEG-2), so a
/// native client is served a master.
fn grant_body(path: &Path, duration: u64, tracks: &Value) -> Value {
    json!({
        "file": {
            "path": path,
            "container": "mkv",
            "size_bytes": std::fs::metadata(path).unwrap().len(),
            "duration_secs": duration,
            "video_codec": "mpeg2video",
            "video_height": 240,
            "video_profile": "Main",
            "audio_tracks_json": "[{\"index\":1,\"codec\":\"aac\",\"channels\":1}]",
            "subtitle_tracks_json": tracks.to_string(),
        },
        "caps": { "containers": ["mp4"], "video_codecs": ["h264"], "audio_codecs": ["aac"] },
        "media_kind": "movie",
        "media_id": 1,
        "sub": "t",
    })
}

async fn grant(app: &axum::Router, body: Value) -> Value {
    let (status, text) = call(app, "POST", "/api/transcode/grant", false, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).unwrap()
}

/// Poll the session's track list until its extraction has finished.
async fn settled(app: &axum::Router, sid: &str) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let (status, text) = call(
            app,
            "GET",
            &format!("/api/transcode/session/{sid}/subtitles"),
            false,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let list: Value = serde_json::from_str(&text).unwrap();
        if list["pending"] == false {
            return list["subtitles"].as_array().unwrap().clone();
        }
        assert!(Instant::now() < deadline, "extraction never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Every served track of the fixture must carry exactly the cues written
/// into it: same count and text (markup aside), at the times the container
/// gives them (read independently with ffprobe), which are the authored times
/// to within the container's start offset.
async fn assert_fixture_cues(app: &axum::Router, fixture: &Path, listed: &[Value], duration: u64) {
    let expected = subs_fixture::tracks(duration);
    assert_eq!(listed.len(), expected.len(), "{listed:?}");
    for (n, want) in expected.iter().enumerate() {
        let key = format!("emb-{}", n + 2);
        let track = listed
            .iter()
            .find(|t| t["key"] == key.as_str())
            .unwrap_or_else(|| panic!("{key} missing from {listed:?}"));
        assert_eq!(track["language"], want.language, "{key}");
        assert_eq!(track["forced"], want.forced, "{key}");
        assert_eq!(track["source"], "embedded", "{key}");
        assert_eq!(track["shifted"], false, "{key}");
        assert_eq!(
            track["title"],
            want.title.map_or(Value::Null, |t| json!(t)),
            "{key}"
        );
        assert_eq!(track["sdh"], want.title.is_some_and(|t| t.contains("SDH")));
        let (status, body) = call(app, "GET", track["url"].as_str().unwrap(), false, None).await;
        assert_eq!(status, StatusCode::OK, "{key}");
        let got = vtt::parse(&body);
        assert!(!want.cues.is_empty());
        assert_eq!(got.len(), want.cues.len(), "{key}:\n{body}");
        let windows = subs_fixture::container_cue_windows(fixture, n + 2);
        assert_eq!(windows.len(), want.cues.len(), "{key}: ffprobe packets");
        for ((cue, (start, end, text)), window) in got.iter().zip(&want.cues).zip(&windows) {
            assert_eq!(&vtt::plain_text(&cue.text), text, "{key}");
            // Millisecond rounding differs between ffprobe's seconds and
            // the muxer's integer timestamps.
            assert!(
                cue.start_ms.abs_diff(window.0) <= 1 && cue.end_ms.abs_diff(window.1) <= 1,
                "{key}: {cue:?} against the container's {window:?}"
            );
            assert!(
                cue.start_ms.abs_diff(*start) <= 50 && cue.end_ms.abs_diff(*end) <= 50,
                "{key}: {cue:?} against the authored {start}..{end}"
            );
        }
    }
}

/// What a session offers for the fixture: `baseline measured` was one track
/// (the forced Spanish stream) in the grant and one rendition in the native
/// master. Now: all four, on first play, from one extraction pass.
#[tokio::test(flavor = "multi_thread")]
async fn every_text_stream_is_offered_with_its_cues_on_first_play() {
    if !subs_fixture::tools_present() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let fixture = subs_fixture::build(tmp.path(), "fixture.mkv", 30, subs_fixture::Video::Pattern);
    let tracks = subs_fixture::probe_subtitle_tracks(&fixture);
    assert_eq!(tracks.as_array().unwrap().len(), 4, "{tracks}");
    let app = build_router(state(&tmp.path().join("scratch")));

    let v = grant(&app, grant_body(&fixture, 30, &tracks)).await;
    let sid = v["sessionId"].as_str().unwrap().to_string();
    // Older clients: the same single (forced) track as before.
    assert_eq!(v["subtitle"]["language"], "spa");
    assert_eq!(v["subtitle"]["forced"], true);

    let listed = settled(&app, &sid).await;
    assert_fixture_cues(&app, &fixture, &listed, 30).await;

    let (status, legacy) = call(
        &app,
        "GET",
        v["subtitle"]["url"].as_str().unwrap(),
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        vtt::parse(&legacy).len(),
        subs_fixture::tracks(30)[1].cues.len()
    );

    let (status, master) = call(
        &app,
        "GET",
        &format!("/api/transcode/session/{sid}/index.m3u8"),
        true,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    eprintln!(
        "AFTER grant.subtitle: 1; session subtitles: {}; native master subtitle renditions: {}\n{master}",
        listed.len(),
        master.matches("TYPE=SUBTITLES").count()
    );
    assert_eq!(master.matches("TYPE=SUBTITLES").count(), 4, "{master}");
    for line in [
        "NAME=\"English\",LANGUAGE=\"eng\",AUTOSELECT=YES,DEFAULT=NO,FORCED=NO,URI=\"subs_emb-2.m3u8\"",
        "NAME=\"Forzados\",LANGUAGE=\"spa\",AUTOSELECT=YES,DEFAULT=NO,FORCED=YES,URI=\"subs_emb-3.m3u8\"",
        "NAME=\"Français SDH\",LANGUAGE=\"fre\",AUTOSELECT=YES,DEFAULT=NO,FORCED=NO,CHARACTERISTICS=\"public.accessibility.describes-music-and-sound\",URI=\"subs_emb-4.m3u8\"",
        "NAME=\"Deutsch\",LANGUAGE=\"ger\",AUTOSELECT=YES,DEFAULT=NO,FORCED=NO,URI=\"subs_emb-5.m3u8\"",
    ] {
        assert!(master.contains(line), "{line}\n{master}");
    }
    // Each rendition's playlist resolves to its own track.
    let (status, playlist) = call(
        &app,
        "GET",
        &format!("/api/transcode/session/{sid}/subs_emb-5.m3u8"),
        true,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(playlist.contains("\nsubs/emb-5.vtt\n"), "{playlist}");

    call(
        &app,
        "POST",
        &format!("/api/transcode/session/{sid}/stop"),
        false,
        None,
    )
    .await;
}

/// The nightly preparation, then playback: every track is in the grant and on
/// disk when the grant returns, and no extraction runs for the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_prepared_fixture_plays_with_every_track_from_the_first_frame() {
    if !subs_fixture::tools_present() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let fixture = subs_fixture::build(tmp.path(), "fixture.mkv", 30, subs_fixture::Video::Pattern);
    let tracks = subs_fixture::probe_subtitle_tracks(&fixture);
    let app = build_router(state(&tmp.path().join("scratch")));

    let (status, text) = call(
        &app,
        "POST",
        "/api/transcode/subtitles/prepare",
        false,
        Some(json!({ "path": fixture, "subtitle_tracks": tracks, "generate": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let summary: Value = serde_json::from_str(&text).unwrap();
    let want = subs_fixture::tracks(30);
    for (n, track) in summary["tracks"].as_array().unwrap().iter().enumerate() {
        assert_eq!(track["key"], format!("emb-{}", n + 2));
        assert_eq!(track["cues"], want[n].cues.len());
        assert_eq!(track["sync"]["status"], "unchecked");
    }
    assert_eq!(summary["tracks"].as_array().unwrap().len(), 4);

    let v = grant(&app, grant_body(&fixture, 30, &tracks)).await;
    let sid = v["sessionId"].as_str().unwrap().to_string();
    let listed = v["subtitles"].as_array().unwrap().clone();
    assert_fixture_cues(&app, &fixture, &listed, 30).await;
    let (_, list) = call(
        &app,
        "GET",
        v["subtitlesUrl"].as_str().unwrap(),
        false,
        None,
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&list).unwrap()["pending"],
        false
    );
    let (_, master) = call(
        &app,
        "GET",
        &format!("/api/transcode/session/{sid}/index.m3u8"),
        true,
        None,
    )
    .await;
    assert_eq!(master.matches("TYPE=SUBTITLES").count(), 4, "{master}");

    call(
        &app,
        "POST",
        &format!("/api/transcode/session/{sid}/stop"),
        false,
        None,
    )
    .await;
}

/// A title whose only subtitles are Blu-ray pictures: before preparation the
/// player is offered nothing; afterwards the text read from them is there when
/// the grant returns. Preparing it again reads no image a second time.
#[tokio::test(flavor = "multi_thread")]
async fn a_title_with_only_picture_subtitles_shows_text_after_preparation() {
    if !subs_fixture::tools_present() || tools().ocr.is_none() {
        eprintln!("SKIP: needs ffmpeg and tesseract");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let movie = tmp.path().join("bluray.mkv");
    let pictures = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/ocr/synthetic_pgs.mkv"
    );
    let args: Vec<String> = [
        "-v",
        "error",
        "-nostdin",
        "-f",
        "lavfi",
        "-i",
        "testsrc=s=320x180:r=24:d=20",
        "-f",
        "lavfi",
        "-i",
        "sine=d=20",
        "-i",
        pictures,
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:0",
        // A second picture track, read out of the same pass.
        "-map",
        "2:0",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-c:a",
        "aac",
        "-c:s",
        "copy",
    ]
    .iter()
    .map(|a| a.to_string())
    .chain([movie.to_string_lossy().into_owned()])
    .collect();
    run_ffmpeg(&args);
    let tracks = json!([
        { "index": 2, "codec": "hdmv_pgs_subtitle", "language": "eng" },
        { "index": 3, "codec": "hdmv_pgs_subtitle", "language": "eng", "title": "Commentary" },
    ]);
    let app = build_router(state(&tmp.path().join("scratch")));
    let before = grant(&app, grant_body(&movie, 20, &tracks)).await;
    assert_eq!(before["subtitles"], json!([]));
    // Left running, the second grant would rejoin this session.
    let sid = before["sessionId"].as_str().unwrap();
    let stop = format!("/api/transcode/session/{sid}/stop");
    call(&app, "POST", &stop, false, None).await;

    let prepare = || {
        call(
            &app,
            "POST",
            "/api/transcode/subtitles/prepare",
            false,
            Some(json!({ "path": movie, "subtitle_tracks": tracks })),
        )
    };
    let (status, text) = prepare().await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let first: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(first["tracks"][0]["key"], "ocr-2");
    assert_eq!(first["tracks"][0]["cues"], 3, "{text}");
    assert_eq!(first["tracks"][1]["key"], "ocr-3");
    assert_eq!(first["tracks"][1]["cues"], 3, "{text}");

    let after = grant(&app, grant_body(&movie, 20, &tracks)).await;
    let listed = after["subtitles"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["source"], "ocr");
    assert_eq!(listed[0]["language"], "eng");
    let (status, vtt) = call(&app, "GET", listed[0]["url"].as_str().unwrap(), false, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(vtt.matches("-->").count(), 3, "{vtt}");

    let (_, text) = prepare().await;
    let again: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(again["tracks"], first["tracks"]);
    let (one, two) = (
        first["seconds"].as_f64().unwrap(),
        again["seconds"].as_f64().unwrap(),
    );
    assert!(two < one / 2.0, "read again: {two} s after {one} s");
}

/// Start and text of every cue in a WebVTT document.
fn cues(vtt: &str) -> Vec<(u64, String)> {
    transcoder::subs::vtt::parse(vtt)
        .into_iter()
        .map(|c| (c.start_ms, c.text))
        .collect()
}

/// Ask until nothing more is on its way.
async fn until_done(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> Value {
    for _ in 0..300 {
        let (status, text) = call(app, method, uri, false, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let list: Value = serde_json::from_str(&text).unwrap();
        if list["pending"] == false {
            return list;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("still pending: {uri}");
}

/// First play of a title nobody prepared, whose only subtitles are pictures:
/// Blu-ray, DVD and broadcast formats, flagged forced, and resumed part-way.
/// The grant does not wait for them; the text turns up in the session's list
/// at the times the picture track has.
#[tokio::test(flavor = "multi_thread")]
async fn picture_subtitles_turn_up_during_a_first_play() {
    if !subs_fixture::tools_present() || tools().ocr.is_none() {
        eprintln!("SKIP: needs ffmpeg and tesseract");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let app = build_router(state(&tmp.path().join("scratch")));
    let (bluray, dvd) = ("hdmv_pgs_subtitle", "dvd_subtitle");
    for (name, from, codec, probed, forced, start) in [
        ("pgs.mkv", "pgs", "copy", bluray, false, 0),
        ("pgs-forced.mkv", "pgs", "copy", bluray, true, 0),
        ("pgs-resumed.mkv", "pgs", "copy", bluray, true, 5),
        ("disc.m2ts", "pgs", "copy", bluray, false, 0),
        ("vobsub.mkv", "dvd", "copy", dvd, false, 0),
        ("dvb.ts", "dvd", "dvbsub", "dvb_subtitle", false, 0),
    ] {
        let pictures = format!(
            "{}/tests/fixtures/ocr/synthetic_{from}.mkv",
            env!("CARGO_MANIFEST_DIR")
        );
        // No line at zero: a track read on its own clock would put the first
        // one there and still look right.
        let expected = match from {
            "pgs" => [3_000, 7_004, 8_714],
            _ => [8_047, 9_798, 17_264],
        };
        let movie = tmp.path().join(name);
        let args = format!(
            "-v error -nostdin -f lavfi -i testsrc=s=720x576:r=25:d=24 -f lavfi -i sine=d=24 \
             -itsoffset 3 -i {pictures} -map 0:v -map 1:a -map 2:0 -c:v libx264 -preset ultrafast -c:a aac \
             -c:s {codec}"
        );
        let mut args: Vec<String> = args.split_whitespace().map(String::from).collect();
        args.push(movie.to_string_lossy().into_owned());
        run_ffmpeg(&args);
        let tracks = json!([{ "index": 2, "codec": probed, "language": "eng", "forced": forced }]);
        let mut body = grant_body(&movie, 20, &tracks);
        body["start_secs"] = json!(start);

        let asked = Instant::now();
        let v = grant(&app, body).await;
        let took = asked.elapsed();
        assert!(
            took < Duration::from_secs(2),
            "{name}: the grant took {took:?}"
        );
        assert_eq!(v["subtitles"], json!([]), "{name}: not read yet");

        let list = until_done(&app, "GET", v["subtitlesUrl"].as_str().unwrap(), None).await;
        eprintln!("{name}: text after {:?}", asked.elapsed());
        let listed = list["subtitles"].as_array().unwrap();
        assert_eq!(listed.len(), 1, "{name}: {list}");
        assert_eq!(listed[0]["source"], "ocr");
        assert_eq!(listed[0]["forced"], forced, "{name}");
        let (_, vtt) = call(&app, "GET", listed[0]["url"].as_str().unwrap(), false, None).await;
        let got = cues(&vtt);
        assert_eq!(got.len(), 3, "{name}: {vtt}");
        for ((at, _), want) in got.iter().zip(expected) {
            assert!(at.abs_diff(want) <= 60, "{name}: {at} for {want}");
        }

        // The next play has it from the start.
        let sid = v["sessionId"].as_str().unwrap();
        let stop = format!("/api/transcode/session/{sid}/stop");
        call(&app, "POST", &stop, false, None).await;
        let again = grant(&app, grant_body(&movie, 20, &tracks)).await;
        assert_eq!(again["subtitles"].as_array().unwrap().len(), 1, "{name}");
        let sid = again["sessionId"].as_str().unwrap();
        let stop = format!("/api/transcode/session/{sid}/stop");
        call(&app, "POST", &stop, false, None).await;
    }
}

/// Reading pictures gives way: it waits while a playback is starting or the
/// machine is loaded, ends when the viewer leaves, and can be turned off.
#[tokio::test(flavor = "multi_thread")]
async fn reading_pictures_waits_its_turn_and_ends_with_the_viewer() {
    if !subs_fixture::tools_present() || tools().ocr.is_none() {
        eprintln!("SKIP: needs ffmpeg and tesseract");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let movie = tmp.path().join("movie.mkv");
    let args = format!(
        "-v error -nostdin -f lavfi -i testsrc=s=320x180:r=24:d=20 -f lavfi -i sine=d=20 \
         -i {}/tests/fixtures/ocr/synthetic_pgs.mkv -map 0:v -map 1:a -map 2:0 -c:v libx264 \
         -preset ultrafast -c:a aac -c:s copy {}",
        env!("CARGO_MANIFEST_DIR"),
        movie.display()
    );
    run_ffmpeg(
        &args
            .split_whitespace()
            .map(String::from)
            .collect::<Vec<_>>(),
    );
    let tracks = json!([{ "index": 2, "codec": "hdmv_pgs_subtitle", "language": "eng" }]);
    let rules = |quiet, max_load| {
        Some(PlayOcr {
            bytes_per_sec: 50_000_000,
            quiet: Duration::from_secs(quiet),
            max_load,
        })
    };
    let path = movie.to_str().unwrap();
    for (n, (rule, waits)) in [
        (rules(3600, f64::INFINITY), true),
        (rules(0, -1.0), true),
        (None, false),
    ]
    .into_iter()
    .enumerate()
    {
        let state = state_reading(&tmp.path().join(format!("scratch{n}")), rule);
        let sessions = state.sessions.clone();
        let app = build_router(state);
        let v = grant(&app, grant_body(&movie, 20, &tracks)).await;
        // Far longer than reading this file takes.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (_, list) = call(
            &app,
            "GET",
            v["subtitlesUrl"].as_str().unwrap(),
            false,
            None,
        )
        .await;
        let list: Value = serde_json::from_str(&list).unwrap();
        assert_eq!(list["subtitles"], json!([]), "case {n}");
        assert_eq!(list["pending"], waits, "case {n}");
        assert_eq!(sessions.image_subtitles_running(path), waits, "case {n}");

        let sid = v["sessionId"].as_str().unwrap();
        let stop = format!("/api/transcode/session/{sid}/stop");
        call(&app, "POST", &stop, false, None).await;
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert!(
            !sessions.image_subtitles_running(path),
            "case {n}: still at it"
        );
    }
}

/// An mp4 a browser plays directly has no session; its tracks are asked for by
/// file, and the first question starts reading them.
#[tokio::test(flavor = "multi_thread")]
async fn a_direct_played_mp4_offers_its_text_track() {
    if !subs_fixture::tools_present() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let srt = tmp.path().join("s.srt");
    std::fs::write(
        &srt,
        "1\n00:00:01,000 --> 00:00:03,000\nOne\n\n2\n00:00:04,000 --> 00:00:07,000\nTwo\n",
    )
    .unwrap();
    let movie = tmp.path().join("movie.mp4");
    let args = format!(
        "-v error -nostdin -f lavfi -i testsrc=s=320x180:r=24:d=8 -f lavfi -i sine=d=8 -i {} \
         -map 0:v -map 1:a -map 2 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac \
         -c:s mov_text -movflags +faststart {}",
        srt.display(),
        movie.display()
    );
    run_ffmpeg(
        &args
            .split_whitespace()
            .map(String::from)
            .collect::<Vec<_>>(),
    );
    let app = build_router(state(&tmp.path().join("scratch")));
    let ask = json!({
        "path": movie, "extract": true,
        "subtitle_tracks": [{ "index": 2, "codec": "mov_text", "language": "eng" }],
    });
    let list = until_done(&app, "POST", "/api/transcode/subtitles/tracks", Some(ask)).await;
    assert_eq!(list["tracks"][0]["key"], "emb-2", "{list}");
    let one = json!({ "path": movie, "key": "emb-2" });
    let (status, vtt) = call(
        &app,
        "POST",
        "/api/transcode/subtitles/track",
        false,
        Some(one),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let got = cues(&vtt);
    assert_eq!(
        got.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(),
        ["One", "Two"]
    );
    assert!(got[0].0.abs_diff(1000) <= 60, "{got:?}");
}

/// A resumed re-encode begins on the segment grid, before the offset asked
/// for, and the grant says where, so subtitles can be placed exactly.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_grant_reports_where_its_media_really_starts() {
    if !subs_fixture::tools_present() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let fixture = subs_fixture::build(tmp.path(), "fixture.mkv", 30, subs_fixture::Video::Pattern);
    let tracks = subs_fixture::probe_subtitle_tracks(&fixture);
    let app = build_router(state(&tmp.path().join("scratch")));
    let mut body = grant_body(&fixture, 30, &tracks);
    body["start_secs"] = json!(7);
    let v = grant(&app, body).await;
    // Two-second segments.
    assert_eq!(v["startSecs"], json!(6.0));
}

fn run_ffmpeg(args: &[String]) -> Duration {
    let started = Instant::now();
    let status = std::process::Command::new("nice")
        .args(["-n", "19"])
        .arg(subs_fixture::ffmpeg_bin())
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
    started.elapsed()
}

fn median(mut runs: Vec<Duration>) -> f64 {
    runs.sort();
    runs[runs.len() / 2].as_secs_f64()
}

/// Wall time of the one-pass extraction against one pass per stream, on a
/// large synthetic file, three runs each after one warm-up read.
/// `SUBS_MEASURE_PROFILE=film` (default) is 256x144 noise for
/// `SUBS_MEASURE_SECS` (default 1500 s ≈ 1.6 GB, a film's packet count);
/// `bulk` is 1280x720 noise (60 s ≈ 1.6 GB in few, huge packets). Results are
/// printed and written as JSON to `SUBS_MEASURE_OUT` when set.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds a multi-gigabyte file; run explicitly"]
async fn measure_one_pass_against_a_pass_per_stream() {
    if !subs_fixture::tools_present() {
        return;
    }
    let profile = std::env::var("SUBS_MEASURE_PROFILE").unwrap_or_else(|_| "film".into());
    let (video, default_secs) = match profile.as_str() {
        "bulk" => (
            subs_fixture::Video::Noise {
                width: 1280,
                height: 720,
            },
            60,
        ),
        _ => (
            subs_fixture::Video::Noise {
                width: 256,
                height: 144,
            },
            1500,
        ),
    };
    let secs: u64 = std::env::var("SUBS_MEASURE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default_secs);
    let root = std::env::var("SUBS_MEASURE_DIR").map(std::path::PathBuf::from);
    let tmp = match &root {
        Ok(dir) => tempfile::tempdir_in(dir).unwrap(),
        Err(_) => tempfile::tempdir().unwrap(),
    };
    let fixture = subs_fixture::build(tmp.path(), "large.mkv", secs, video);
    let bytes = std::fs::metadata(&fixture).unwrap().len();
    let input = fixture.to_string_lossy().into_owned();
    let out = |n: usize| {
        tmp.path()
            .join(format!("o{n}.vtt"))
            .to_string_lossy()
            .into_owned()
    };
    let all: Vec<(i64, String)> = (0..4).map(|n| (n as i64 + 2, out(n))).collect();
    let one_pass = transcoder::args::subtitle_tracks_vtt_args(&input, &all);

    // Warm the page cache so neither side pays the first read.
    run_ffmpeg(&one_pass);
    let mut single = Vec::new();
    let mut separate = Vec::new();
    for _ in 0..3 {
        single.push(run_ffmpeg(&one_pass));
        let started = Instant::now();
        for (index, path) in &all {
            run_ffmpeg(&transcoder::args::sidecar_vtt_args(&input, *index, path));
        }
        separate.push(started.elapsed());
    }
    for (n, track) in subs_fixture::tracks(secs).iter().enumerate() {
        let cues = vtt::parse(&std::fs::read_to_string(out(n)).unwrap());
        assert_eq!(cues.len(), track.cues.len(), "stream {}", n + 2);
    }

    let result = json!({
        "data": "synthetic: looped MPEG-2 noise + AAC, 3 SubRip + 1 ASS streams, Matroska",
        "profile": profile,
        "file_bytes": bytes,
        "duration_secs": secs,
        "text_streams": 4,
        "one_pass_secs_median_of_3": median(single.clone()),
        "one_pass_secs": single.iter().map(Duration::as_secs_f64).collect::<Vec<_>>(),
        "pass_per_stream_secs_median_of_3": median(separate.clone()),
        "pass_per_stream_secs": separate.iter().map(Duration::as_secs_f64).collect::<Vec<_>>(),
        "page_cache": "warm",
        "nice": 19,
    });
    eprintln!("MEASURED {result}");
    if let Ok(path) = std::env::var("SUBS_MEASURE_OUT") {
        std::fs::write(path, serde_json::to_string_pretty(&result).unwrap()).unwrap();
    }
}

/// Time from the grant request to every subtitle file being present, on a
/// cache hit (the file was prepared before) and on a miss, for the 30 s
/// fixture. Ten sessions each; printed and written to `SUBS_MEASURE_OUT`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "timing run; run explicitly"]
async fn measure_session_start_to_all_subtitles_present() {
    if !subs_fixture::tools_present() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let fixture = subs_fixture::build(tmp.path(), "fixture.mkv", 30, subs_fixture::Video::Pattern);
    let tracks = subs_fixture::probe_subtitle_tracks(&fixture);
    let mut rows = Vec::new();
    // Reference: the same file granted as if it had no subtitle streams.
    let mut bare_ms = Vec::new();
    for run in 0..10 {
        let st = state(&tmp.path().join(format!("scratch-bare-{run}")));
        let app = build_router(st.clone());
        let started = Instant::now();
        let v = grant(&app, grant_body(&fixture, 30, &json!([]))).await;
        bare_ms.push(started.elapsed());
        st.sessions.stop(v["sessionId"].as_str().unwrap()).await;
    }
    rows.push(json!({
        "cache": "no subtitle streams (reference)",
        "grant_ms_median_of_10": median(bare_ms) * 1000.0,
    }));
    for hit in [false, true] {
        let mut grant_ms = Vec::new();
        let mut all_present_ms = Vec::new();
        let mut listed_in_grant = Vec::new();
        for run in 0..10 {
            let scratch = tmp.path().join(format!("scratch-{hit}-{run}"));
            let st = state(&scratch);
            let app = build_router(st.clone());
            if hit {
                let (status, _) = call(
                    &app,
                    "POST",
                    "/api/transcode/subtitles/prepare",
                    false,
                    Some(json!({ "path": fixture, "subtitle_tracks": tracks })),
                )
                .await;
                assert_eq!(status, StatusCode::OK);
            }
            let started = Instant::now();
            let v = grant(&app, grant_body(&fixture, 30, &tracks)).await;
            grant_ms.push(started.elapsed());
            let sid = v["sessionId"].as_str().unwrap().to_string();
            listed_in_grant.push(v["subtitles"].as_array().unwrap().len());
            // "Present" = the session can serve all four tracks.
            loop {
                let mut present = 0;
                for n in 2..6 {
                    if let Some(p) = st
                        .sessions
                        .subtitle_track_path(&sid, &format!("emb-{n}"))
                        .await
                        && p.exists()
                    {
                        present += 1;
                    }
                }
                if present == 4 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            all_present_ms.push(started.elapsed());
            st.sessions.stop(&sid).await;
        }
        rows.push(json!({
            "cache": if hit { "hit" } else { "miss" },
            "tracks_listed_in_grant": listed_in_grant,
            "grant_ms_median_of_10": median(grant_ms) * 1000.0,
            "all_subtitle_files_present_ms_median_of_10": median(all_present_ms.clone()) * 1000.0,
            "all_subtitle_files_present_ms_max": all_present_ms.iter().max().unwrap().as_secs_f64() * 1000.0,
        }));
    }
    let result = json!({
        "data": "synthetic: 30 s h264 + aac Matroska, 3 SubRip + 1 ASS streams",
        "rows": rows,
    });
    eprintln!("MEASURED {result}");
    if let Ok(path) = std::env::var("SUBS_MEASURE_OUT") {
        std::fs::write(path, serde_json::to_string_pretty(&result).unwrap()).unwrap();
    }
}
