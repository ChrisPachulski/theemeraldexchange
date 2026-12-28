//! The playback monitor must speak the real wire format, including signed
//! manifest entries and the stop URL. All listeners, media and identities
//! here are local to this run. CI builds the two worker binaries first.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::{sleep, timeout};

use crate::testutil::{add_member, cookie, member, state_in};

fn isolated(bin: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .current_dir(dir)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

async fn port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
#[ignore = "requires ffmpeg, ffprobe, python3 and built media-core and transcoder binaries"]
async fn playback_probe_decodes_and_releases_a_real_session() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let bins = std::env::current_exe().unwrap();
    let bins = bins.parent().unwrap().parent().unwrap();
    let movies = dir.join("Movies");
    fs::create_dir(&movies).unwrap();
    fs::write(
        dir.join("captions.srt"),
        "1\n00:00:06,000 --> 00:00:10,000\nA fixture caption.\n",
    )
    .unwrap();
    let generated = isolated(Path::new("ffmpeg"), &dir)
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=size=160x90:rate=24:duration=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=330:duration=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=550:duration=12",
            "-i",
            "captions.srt",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-map",
            "3:s",
            "-c:s",
            "mov_text",
            "-metadata:s:s:0",
            "language=eng",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=spa",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-g",
            "24",
            "-c:a",
            "aac",
            "Movies/Monitor (2026).mp4",
        ])
        .status()
        .await
        .unwrap();
    assert!(generated.success());
    let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = gateway.local_addr().unwrap().port();
    let tc_port = port().await;
    let tc = format!("http://127.0.0.1:{tc_port}");
    let secret = uuid::Uuid::new_v4().to_string();
    let mut transcoder = isolated(&bins.join("transcoder"), &dir)
        .env("TRANSCODER_PORT", tc_port.to_string())
        .env("TRANSCODER_TMP_DIR", dir.join("scratch"))
        .env("TRANSCODER_MEDIA_ROOT", &movies)
        .env("TRANSCODER_FORCE_CPU", "1")
        .env("TRANSCODER_KEYFRAME_WARM", "0")
        .env("INTERNAL_PRINCIPAL_SECRET", &secret)
        .env("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce")
        .spawn()
        .unwrap();
    timeout(Duration::from_secs(15), async {
        loop {
            assert!(
                transcoder.try_wait().unwrap().is_none(),
                "transcoder exited"
            );
            if reqwest::get(format!("{tc}/health"))
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("transcoder startup");

    let mc_port = port().await;
    let mc = format!("http://127.0.0.1:{mc_port}");
    let path = dir.join("media.db");
    let db = media_core::db::Db::connect(path.to_str().unwrap())
        .await
        .unwrap();
    let mut media = isolated(&bins.join("media-core"), &dir)
        .env("MEDIA_CORE_PORT", mc_port.to_string())
        .env("MEDIA_DB_PATH", &path)
        .env("MEDIA_LIBRARY_PATHS", &movies)
        .env("MEDIA_TRANSCODER_URL", &tc)
        .env("INTERNAL_PRINCIPAL_SECRET", &secret)
        .env("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce")
        .spawn()
        .unwrap();
    let movie = timeout(Duration::from_secs(20), async {
        loop {
            assert!(media.try_wait().unwrap().is_none(), "media-core exited");
            if let Some(id) = sqlx::query_scalar::<_, i64>("SELECT id FROM movies")
                .fetch_optional(&db.pool)
                .await
                .unwrap()
            {
                return id;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("media-core did not index the fixture");

    let st = state_in(
        &temp,
        &[
            ("MEDIA_DB_PATH", path.to_str().unwrap()),
            ("MEDIA_CORE_URL", &mc),
            ("MEDIA_TRANSCODER_URL", &tc),
            ("USE_MEDIA_CORE", "1"),
            ("IPTV_DISABLED", "1"),
            ("INTERNAL_PRINCIPAL_SECRET", &secret),
        ],
    )
    .await;
    let viewer = "workos:user_01E4ZCR3C56J083X43JQXF3JK5";
    add_member(&st, viewer, "Viewer", "user").await;
    let browser_cookie = cookie(&st, viewer, "Viewer");
    let other_cookie = member(
        &st,
        "workos:user_01E4ZCR3C56J083X43JQXF3JK6",
        "Other viewer",
        "user",
    )
    .await;
    let sid = auth::ensure_server_id(&st.auth.pool).await.unwrap();
    let token = auth::device_tokens::mint(
        &st.auth.pool,
        st.auth.device_keys.as_deref().unwrap(),
        &auth::device_tokens::MintInput {
            sub: viewer,
            role: auth::Role::User,
            admin_allowed: true,
            auth_mode: auth::AuthMode::Workos,
            device_id: "probe",
            device_platform: "tvos",
            device_name: "Probe",
            username: Some("Viewer"),
            server_id: &sid,
        },
    )
    .await
    .unwrap();
    let config = dir.join("config.json");
    fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&config)
        .unwrap()
        .write_all(
            json!({"movie_id": movie, "device_token": token})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let server =
        tokio::spawn(async move { axum::serve(gateway, crate::router(st)).await.unwrap() });
    // Reuse the indexed synthetic clip as a single episode so the same
    // isolated stack exercises the real scan → gateway → client projection.
    let show = sqlx::query("INSERT INTO shows(title,added_at) VALUES ('Fixture','2026-01-01')")
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
    sqlx::query("INSERT INTO episodes(show_id,season,episode,title,file_id) SELECT ?,1,1,'Pilot',file_id FROM movies WHERE id=?")
        .bind(show).bind(movie).execute(&db.pool).await.unwrap();
    let listing: Value = reqwest::Client::new()
        .get(format!(
            "http://127.0.0.1:{backend_port}/api/media/shows/{show}/episodes"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let facts = &listing["items"][0]["file_info"];
    assert_eq!(facts["video_height"], 90);
    assert_eq!(facts["video_codec"], "h264");
    assert_eq!(facts["duration_secs"], 12);
    assert_eq!(facts["audio"][0]["codec"], "aac");
    assert_eq!(facts["audio"].as_array().unwrap().len(), 2);
    assert!(!listing.to_string().contains("Monitor (2026).mp4"));
    let history: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(history, 0, "browsing an episode wrote progress");

    let api = format!("http://127.0.0.1:{backend_port}");
    let client = reqwest::Client::new();
    let watch_url = format!("{api}/api/media/watch");
    client
        .post(&watch_url)
        .bearer_auth(&token)
        .json(&json!({"media_kind": "movie", "media_id": movie, "position_secs": 6, "duration_secs": 12}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let watch: Value = client
        .get(&watch_url)
        .header("cookie", &browser_cookie)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(watch["items"][0]["media_id"], movie);
    assert_eq!(watch["items"][0]["position_secs"], 6);
    let other_watch: Value = client
        .get(&watch_url)
        .header("cookie", &other_cookie)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(other_watch["items"], json!([]));

    // This MP4 is progressively playable. An MSE viewer needs a master with
    // both tracks, including at the saved position from another client.
    let grant_url = format!("{api}/api/media/playback/movie/{movie}");
    let direct: Value = client
        .post(&grant_url)
        .header("cookie", &browser_cookie)
        .json(&json!({"video_codecs": ["h264"], "containers": ["mp4"]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(direct["delivery"], "progressive");
    let resumed: Value = client.post(&grant_url).header("cookie", &browser_cookie)
        .json(&json!({"video_codecs": ["h264"], "containers": ["mp4"], "alt_audio": true, "start_secs": 6}))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(resumed["delivery"], "hls");
    let master = client
        .get(format!("{api}{}", resumed["url"].as_str().unwrap()))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let audio = master
        .lines()
        .filter(|line| line.starts_with("#EXT-X-MEDIA:TYPE=AUDIO"));
    let tracks: Vec<_> = audio.collect();
    assert_eq!(tracks.len(), 2);
    assert!(tracks.iter().any(|row| row.contains("LANGUAGE=\"eng\"")));
    assert!(
        tracks
            .iter()
            .any(|row| row.contains("LANGUAGE=\"spa\"") && row.contains("URI="))
    );

    let subtitles_url = format!("{api}{}", resumed["subtitlesUrl"].as_str().unwrap());
    let caption = timeout(Duration::from_secs(10), async {
        loop {
            let list: Value = client
                .get(&subtitles_url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if let Some(url) = list["subtitles"]
                .as_array()
                .unwrap()
                .iter()
                .find_map(|track| track["url"].as_str())
            {
                break client
                    .get(format!("{api}{url}"))
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("embedded caption on resumed HLS");
    assert!(caption.contains("A fixture caption."));
    client
        .post(format!("{api}{}", resumed["stopUrl"].as_str().unwrap()))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let probe = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/playback-probe.py");
    let response = isolated(Path::new("python3"), &dir)
        .arg("-I")
        .arg(probe)
        .arg("--frame")
        .arg(&config)
        .env("PORT", backend_port.to_string())
        .env("MEDIA_CORE_URL", &mc)
        .env("MEDIA_TRANSCODER_URL", &tc)
        .stdout(Stdio::piped())
        .output()
        .await
        .unwrap();
    let health: Value = reqwest::get(format!("{tc}/health"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    transcoder.kill().await.unwrap();
    let fallback: Value = client
        .post(&grant_url)
        .header("cookie", &browser_cookie)
        .json(&json!({"video_codecs": ["h264"], "containers": ["mp4"], "alt_audio": true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        fallback["delivery"], "progressive",
        "worker outage must not strand a playable file"
    );
    let direct_bytes = client
        .get(format!("{api}{}", fallback["url"].as_str().unwrap()))
        .header("range", "bytes=0-63")
        .send()
        .await
        .unwrap();
    assert_eq!(direct_bytes.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(direct_bytes.bytes().await.unwrap().len(), 64);
    server.abort();
    media.kill().await.unwrap();
    assert_eq!(health["active"], 0, "probe leaked a transcode session");
    assert_eq!(
        response.stdout,
        b"ok: frame\n",
        "{}",
        String::from_utf8_lossy(&response.stdout)
    );
    assert!(response.status.success());
}
