//! Upload -> queue -> one conversion into an HLS ladder -> static playback.
//! These run real ffmpeg/ffprobe; they skip (with a message) if it is missing.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::json;
use std::process::Command;
use studio::media::jobs;

fn make_clip(path: &std::path::Path, size: &str, secs: u32, audio: bool) {
    let mut c = Command::new("ffmpeg");
    c.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
    ])
    .arg(format!("testsrc2=size={size}:rate=24:duration={secs}"));
    if audio {
        c.args(["-f", "lavfi", "-i"])
            .arg(format!("sine=frequency=440:duration={secs}"));
    }
    c.args([
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
    ]);
    if audio {
        c.args(["-c:a", "aac", "-shortest"]);
    }
    assert!(c.args(["-f", "mp4"]).arg(path).status().unwrap().success());
}

async fn upload(
    h: &Harness,
    f: &Fixture,
    owner: &Login,
    title: &str,
    bytes: Vec<u8>,
) -> (String, Resp) {
    let v = h
        .json(
            Method::POST,
            &f.host,
            "/api/admin/videos",
            Some(owner),
            json!({"title": title, "free": true}),
        )
        .await;
    assert_eq!(v.status, StatusCode::CREATED);
    let id = v.json()["id"].as_str().unwrap().to_string();
    let r = h
        .send(Req {
            method: Some(Method::PUT),
            host: f.host.clone(),
            uri: format!("/api/admin/videos/{id}/source"),
            login: Some(owner.clone()),
            raw: Some((bytes, "application/octet-stream")),
            ..Default::default()
        })
        .await;
    (id, r)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upload_is_converted_once_into_a_ladder_under_the_tenant_prefix() {
    if !have_ffmpeg() {
        eprintln!("SKIP: ffmpeg not found");
        return;
    }
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;
    let owner = h.session_for(&a.id, &a.owner_id).await;
    let clip = h.dir.path().join("clip.mp4");
    make_clip(&clip, "854x480", 9, true);
    let bytes = std::fs::read(&clip).unwrap();
    let b_files = tenant_files(&h, &b.id);

    let (id, r) = upload(&h, &a, &owner, "Real clip", bytes.clone()).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text());
    assert_eq!(r.json()["bytes"].as_u64().unwrap(), bytes.len() as u64);
    let job_of = |list: &serde_json::Value| -> Vec<serde_json::Value> {
        list["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|j| j["video_id"] == id.as_str())
            .cloned()
            .collect()
    };
    let jobs_list = h.get(&a.host, "/api/admin/jobs", Some(&owner)).await.json();
    assert_eq!(job_of(&jobs_list)[0]["status"], "queued");
    assert_eq!(
        h.get(&a.host, &format!("/api/admin/videos/{id}"), Some(&owner))
            .await
            .json()["media_status"],
        "queued"
    );
    // Not playable before conversion, even once published.
    h.json(
        Method::PATCH,
        &a.host,
        &format!("/api/admin/videos/{id}"),
        Some(&owner),
        json!({"state": "published"}),
    )
    .await;
    assert_eq!(
        h.json(
            Method::POST,
            &a.host,
            &format!("/api/videos/{id}/play"),
            None,
            json!({})
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    jobs::drain(&h.state).await;

    let v = h
        .get(&a.host, &format!("/api/admin/videos/{id}"), Some(&owner))
        .await
        .json();
    assert_eq!(v["media_status"], "ready", "{v}");
    assert_eq!(
        v["renditions"], "480p,360p",
        "never upscaled: a 480p source gets 480p and 360p"
    );
    assert_eq!(v["duration_secs"], 9);
    assert_eq!(v["has_thumb"], true);
    let done = h.get(&a.host, "/api/admin/jobs", Some(&owner)).await.json();
    assert_eq!(job_of(&done)[0]["status"], "done");
    assert_eq!(job_of(&done)[0]["attempts"], 1);

    // Files: under t/<tenant>/v/<video>/ and nowhere else.
    let files = tenant_files(&h, &a.id);
    let mine: Vec<&String> = files.keys().filter(|k| k.contains(&id)).collect();
    for expected in [
        "source",
        "thumb.jpg",
        "hls/master.m3u8",
        "hls/v0/index.m3u8",
        "hls/v0/init_0.mp4",
        "hls/v0/seg_00000.m4s",
        "hls/v1/index.m3u8",
        "hls/v1/seg_00002.m4s",
    ] {
        assert!(
            mine.iter()
                .any(|k| k.as_str() == format!("v/{id}/{expected}")),
            "missing {expected} in {mine:?}"
        );
    }
    assert_eq!(
        tenant_files(&h, &b.id),
        b_files,
        "nothing was written under another tenant"
    );
    let on_disk: u64 = mine.iter().map(|k| files[*k].len() as u64).sum();
    assert_eq!(
        v["storage_bytes"].as_u64().unwrap(),
        on_disk,
        "storage counter is the bytes on disk (source + ladder + thumbnail)"
    );
    assert!(
        std::fs::read_dir(h.dir.path().join("work"))
            .unwrap()
            .next()
            .is_none(),
        "work directory cleaned up"
    );

    // Playback is plain file serving now: fetch what a player would, and let
    // ffprobe confirm the bytes are real H.264 + AAC fMP4.
    let grant = h
        .json(
            Method::POST,
            &a.host,
            &format!("/api/videos/{id}/play"),
            None,
            json!({}),
        )
        .await;
    assert_eq!(grant.status, StatusCode::OK);
    let manifest = grant.json()["manifest_url"].as_str().unwrap().to_string();
    let prefix = manifest.trim_end_matches("master.m3u8").to_string();
    let master = h.get(&a.host, &manifest, None).await.text();
    assert!(
        master.contains("RESOLUTION=854x480") && master.contains("RESOLUTION=640x360"),
        "{master}"
    );
    assert!(master.contains("avc1.") && master.contains("mp4a.40.2"));
    let index = h
        .get(&a.host, &format!("{prefix}v0/index.m3u8"), None)
        .await
        .text();
    assert!(
        index.contains("#EXT-X-PLAYLIST-TYPE:VOD")
            && index.contains("#EXT-X-ENDLIST")
            && index.contains("#EXT-X-MAP:URI=\"init_0.mp4\""),
        "{index}"
    );
    assert_eq!(index.matches("#EXTINF").count(), 3, "9 s in 4 s segments");
    let mut media = h
        .get(&a.host, &format!("{prefix}v0/init_0.mp4"), None)
        .await
        .body;
    media.extend(
        h.get(&a.host, &format!("{prefix}v0/seg_00000.m4s"), None)
            .await
            .body,
    );
    let probe_file = h.dir.path().join("probe.mp4");
    std::fs::write(&probe_file, &media).unwrap();
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,height",
            "-of",
            "csv=p=0",
        ])
        .arg(&probe_file)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("h264,480") && text.contains("aac"),
        "ffprobe saw: {text}"
    );
    assert!(
        h.get(&a.host, &format!("/media/thumb/{id}"), None)
            .await
            .body
            .starts_with(&[0xff, 0xd8, 0xff])
    );

    // Second viewer, tenth viewer: no new conversion, no job, same files.
    for _ in 0..10 {
        let g = h
            .json(
                Method::POST,
                &a.host,
                &format!("/api/videos/{id}/play"),
                None,
                json!({}),
            )
            .await
            .json();
        assert_eq!(
            h.get(&a.host, g["manifest_url"].as_str().unwrap(), None)
                .await
                .status,
            StatusCode::OK
        );
    }
    assert_eq!(
        job_of(&h.get(&a.host, "/api/admin/jobs", Some(&owner)).await.json()).len(),
        1,
        "still exactly one conversion job for this video"
    );
    assert_eq!(h.state.db.platform().pending_jobs().await.unwrap(), 0);

    // Deleting the video removes its files.
    assert_eq!(
        h.send(Req {
            method: Some(Method::DELETE),
            host: a.host.clone(),
            uri: format!("/api/admin/videos/{id}"),
            login: Some(owner.clone()),
            ..Default::default()
        })
        .await
        .status,
        StatusCode::OK
    );
    assert!(!tenant_files(&h, &a.id).keys().any(|k| k.contains(&id)));
    assert_eq!(
        h.get(&a.host, &manifest, None).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hostile_and_broken_uploads_fail_safely() {
    if !have_ffmpeg() {
        eprintln!("SKIP: ffmpeg not found");
        return;
    }
    let h = Harness::with(|c| c.max_upload_bytes = 3_000_000).await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;
    let owner = h.session_for(&a.id, &a.owner_id).await;

    // Give B a REAL source video, then try to get A's packager to read it.
    let clip = h.dir.path().join("b.mp4");
    make_clip(&clip, "320x240", 2, false);
    let b_source = h
        .dir
        .path()
        .join("media/t")
        .join(b.id.as_str())
        .join("v")
        .join(&b.video_paid)
        .join("source");
    std::fs::copy(&clip, &b_source).unwrap();
    let p = b_source.to_string_lossy();
    let attacks: Vec<(&str, Vec<u8>)> = vec![
        (
            "hls playlist naming B's file",
            format!("#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\n{p}\n#EXT-X-ENDLIST\n")
                .into_bytes(),
        ),
        (
            "hls playlist via file: url",
            format!("#EXTM3U\n#EXTINF:10,\nfile://{p}\n#EXT-X-ENDLIST\n").into_bytes(),
        ),
        (
            "concat script naming B's file",
            format!("ffconcat version 1.0\nfile '{p}'\n").into_bytes(),
        ),
        (
            "concat script naming the database",
            format!(
                "ffconcat version 1.0\nfile '{}'\n",
                h.dir.path().join("studio.db").display()
            )
            .into_bytes(),
        ),
        ("plain text", b"this is not a video".to_vec()),
        (
            "truncated mp4 header",
            vec![
                0, 0, 0, 0x18, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm',
            ],
        ),
    ];
    let mut ids = Vec::new();
    for (name, bytes) in &attacks {
        let (id, r) = upload(&h, &a, &owner, name, bytes.clone()).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{name}");
        ids.push(id);
    }
    jobs::drain(&h.state).await;
    for ((name, _), id) in attacks.iter().zip(&ids) {
        let v = h
            .get(&a.host, &format!("/api/admin/videos/{id}"), Some(&owner))
            .await
            .json();
        assert_eq!(v["media_status"], "failed", "{name}: {v}");
        let files = tenant_files(&h, &a.id);
        assert!(
            !files.keys().any(|k| k.starts_with(&format!("v/{id}/hls"))),
            "{name}: produced output from a non-video"
        );
    }
    // The failure message shown to the uploader is generic (no paths, no ffmpeg text).
    let jobs_json = h.get(&a.host, "/api/admin/jobs", Some(&owner)).await.text();
    assert!(jobs_json.contains("not a supported video file"));
    assert!(
        !jobs_json.contains("/media/")
            && !jobs_json.contains(b.id.as_str())
            && !jobs_json.contains("studio.db"),
        "{jobs_json}"
    );

    // Size limit, empty body, and uploads to ids that are not this tenant's videos.
    let (_, big) = upload(&h, &a, &owner, "too big", vec![0u8; 3_000_001]).await;
    assert_eq!(big.status, StatusCode::PAYLOAD_TOO_LARGE);
    let (_, empty) = upload(&h, &a, &owner, "empty", Vec::new()).await;
    assert_eq!(empty.status, StatusCode::BAD_REQUEST);
    let b_files = tenant_files(&h, &b.id);
    for target in [b.video_paid.as_str(), "v_missing", "..%2f..%2fx"] {
        let r = h
            .send(Req {
                method: Some(Method::PUT),
                host: a.host.clone(),
                uri: format!("/api/admin/videos/{target}/source"),
                login: Some(owner.clone()),
                raw: Some((b"data".to_vec(), "application/octet-stream")),
                ..Default::default()
            })
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{target}");
    }
    assert_eq!(tenant_files(&h, &b.id), b_files);
    assert!(
        std::fs::read_dir(h.dir.path().join("work"))
            .unwrap()
            .next()
            .is_none(),
        "no upload temp files left behind"
    );
}

#[tokio::test]
async fn queue_hands_each_job_to_one_worker() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;
    let j1 = a.db.enqueue_package(&a.video_draft).await.unwrap();
    let j2 = b.db.enqueue_package(&b.video_draft).await.unwrap();
    let p = h.state.db.platform();
    assert_eq!(p.pending_jobs().await.unwrap(), 2);
    // Many workers racing for two jobs: each job is claimed exactly once, and
    // each claim carries the tenant that owns it.
    let claims = futures_util::future::join_all((0..8).map(|_| p.claim_next_job())).await;
    let got: Vec<_> = claims.into_iter().filter_map(|c| c.unwrap()).collect();
    assert_eq!(got.len(), 2);
    let find = |job: &str| got.iter().find(|c| c.job_id == job).unwrap();
    assert_eq!(find(&j1).tenant, a.id);
    assert_eq!(find(&j2).tenant, b.id);
    assert_eq!(find(&j1).video_id, a.video_draft);
    assert!(p.claim_next_job().await.unwrap().is_none());
    // A crash mid-job: interrupted jobs go back in the queue at the next start.
    assert_eq!(p.requeue_interrupted_jobs().await.unwrap(), 2);
    assert!(p.claim_next_job().await.unwrap().is_some());
}
