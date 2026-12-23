//! Play start for a PACKAGED video: time from sending the play request to
//! the first bytes of the first media segment, over real HTTP on localhost.
//!
//!   cargo run --release -p studio --example playstart
//!
//! It makes a 60 s 1080p HEVC source (the same kind the baseline had to
//! convert for every viewer), uploads it through the normal ingest path,
//! waits for the one-time conversion, then plays it 20 times as a signed-in
//! subscriber, and then as 50 and 200 viewers at once. Each HTTP request uses
//! a new TCP connection (no keep-alive), which is the slow case.

use std::net::SocketAddr;
use std::time::{Duration, Instant};
use studio::config::Config;
use studio::db::{Role, VideoPatch};
use studio::media::jobs;
use studio::state::AppState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const HOST: &str = "bench.studio.test";
const PASSWORD: &str = "bench password 123";

struct Http {
    status: u16,
    headers: String,
    body: Vec<u8>,
    /// When the first body byte arrived.
    first_byte: Instant,
}

async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    cookie: &str,
    csrf: &str,
    body: &str,
) -> Http {
    let mut s = TcpStream::connect(addr).await.expect("connect");
    s.set_nodelay(true).ok();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n");
    if !cookie.is_empty() {
        req.push_str(&format!("Cookie: {cookie}\r\n"));
    }
    if !csrf.is_empty() {
        req.push_str(&format!("X-CSRF-Token: {csrf}\r\n"));
    }
    if method != "GET" {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).await.expect("write");
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut first_byte = None;
    let mut header_end = None;
    loop {
        let n = s.read(&mut chunk).await.expect("read");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
        }
        if first_byte.is_none() && header_end.is_some_and(|h| buf.len() > h) {
            first_byte = Some(Instant::now());
        }
    }
    let h = header_end.expect("http response");
    let headers = String::from_utf8_lossy(&buf[..h]).into_owned();
    let status = headers
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Http {
        status,
        headers,
        body: buf[h..].to_vec(),
        first_byte: first_byte.unwrap_or_else(Instant::now),
    }
}

fn first_uri(playlist: &str) -> String {
    playlist
        .lines()
        .find(|l| !l.starts_with('#') && !l.trim().is_empty())
        .expect("uri in playlist")
        .trim()
        .to_string()
}

/// One viewer: play request -> master -> variant -> init -> first segment.
/// Returns (time to first segment byte, time to the whole first segment, segment bytes).
async fn one_play(
    addr: SocketAddr,
    video: &str,
    cookie: &str,
    csrf: &str,
) -> Result<(Duration, Duration, usize), String> {
    let t0 = Instant::now();
    let grant = http(
        addr,
        "POST",
        &format!("/api/videos/{video}/play"),
        cookie,
        csrf,
        "{}",
    )
    .await;
    if grant.status != 200 {
        return Err(format!("play request refused: {}", grant.status));
    }
    let v: serde_json::Value = serde_json::from_slice(&grant.body).map_err(|e| e.to_string())?;
    let manifest = v["manifest_url"]
        .as_str()
        .ok_or("no manifest_url")?
        .to_string();
    let base = manifest.trim_end_matches("master.m3u8").to_string();
    let master = http(addr, "GET", &manifest, "", "", "").await;
    let variant = first_uri(&String::from_utf8_lossy(&master.body));
    let index = http(addr, "GET", &format!("{base}{variant}"), "", "", "").await;
    let index_text = String::from_utf8_lossy(&index.body).into_owned();
    let dir = variant
        .rsplit_once('/')
        .map(|(d, _)| format!("{d}/"))
        .unwrap_or_default();
    let init = index_text
        .lines()
        .find_map(|l| {
            l.strip_prefix("#EXT-X-MAP:URI=\"")
                .and_then(|r| r.strip_suffix('"'))
        })
        .ok_or("no init segment")?
        .to_string();
    let init_res = http(addr, "GET", &format!("{base}{dir}{init}"), "", "", "").await;
    let seg = http(
        addr,
        "GET",
        &format!("{base}{dir}{}", first_uri(&index_text)),
        "",
        "",
        "",
    )
    .await;
    if init_res.status != 200 || seg.status != 200 || seg.body.len() < 1000 {
        return Err(format!(
            "segment fetch failed: {} {} ({} bytes)",
            init_res.status,
            seg.status,
            seg.body.len()
        ));
    }
    Ok((seg.first_byte - t0, t0.elapsed(), seg.body.len()))
}

fn stats(mut v: Vec<f64>) -> (f64, f64, f64) {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[0], v[v.len() / 2], v[v.len() - 1])
}

async fn ffmpeg(args: &[&str]) {
    let ok = tokio::process::Command::new("ffmpeg")
        .args(args)
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(ok, "ffmpeg failed");
}

#[tokio::main]
async fn main() {
    let dir = std::env::temp_dir().join(format!("studio-playstart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = Config {
        base_domain: "studio.test".into(),
        data_dir: dir.join("data"),
        auth_rate_max: 1_000_000,
        ..Config::default()
    };
    let state = AppState::open(cfg).await.expect("state");
    let tenant = state
        .db
        .platform()
        .create_tenant("bench", "Bench")
        .await
        .unwrap();
    let db = state.db.tenant(&tenant.id);
    let hash = state.hasher.hash(PASSWORD).await;
    let member = db
        .create_user("viewer@bench.test", "Viewer", Role::Member, Some(&hash))
        .await
        .unwrap();
    let plan = db.create_plan("Plan", 100, "USD", "month").await.unwrap();
    db.set_subscription(&member.id, &plan.id, "active", None)
        .await
        .unwrap();
    let video = db.create_video("Bench film", "", false).await.unwrap();

    eprintln!("making a 60 s 1080p HEVC source...");
    let src = dir.join("source.mkv");
    ffmpeg(&[
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=1920x1080:rate=30:duration=60",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=60",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        "log-level=error",
        "-pix_fmt",
        "yuv420p",
        "-b:v",
        "6M",
        "-c:a",
        "aac",
        "-b:a",
        "160k",
        "-shortest",
        src.to_str().unwrap(),
    ])
    .await;
    eprintln!("converting once into the HLS ladder...");
    let t = Instant::now();
    jobs::ingest_source(&state, &tenant.id, &video.id, &src)
        .await
        .expect("ingest");
    jobs::drain(&state).await;
    let packaging = t.elapsed();
    db.update_video(
        &video.id,
        &VideoPatch {
            state: Some("published".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let v = db.video(&video.id).await.unwrap().unwrap();
    assert_eq!(v.media_status, "ready", "packaging failed");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = studio::routes::app(state.clone());
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let login = http(
        addr,
        "POST",
        "/api/auth/login",
        "",
        "",
        &serde_json::json!({"email": "viewer@bench.test", "password": PASSWORD}).to_string(),
    )
    .await;
    assert_eq!(login.status, 200, "login");
    let cookie = login
        .headers
        .lines()
        .find_map(|l| l.strip_prefix("set-cookie: "))
        .and_then(|c| c.split(';').next())
        .expect("cookie")
        .to_string();
    let csrf = serde_json::from_slice::<serde_json::Value>(&login.body).unwrap()["csrf"]
        .as_str()
        .unwrap()
        .to_string();

    println!(
        "cores={}  source: 60 s 1080p30 HEVC/AAC  ladder: {}",
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0),
        v.renditions
    );
    println!(
        "one-time conversion at upload: {:.1} s (stored {:.1} MB)",
        packaging.as_secs_f64(),
        v.storage_bytes as f64 / 1e6
    );

    let _ = one_play(addr, &video.id, &cookie, &csrf).await; // warm the page cache once
    println!("\n== one viewer at a time: play request -> first segment bytes (20 runs) ==");
    let (mut first, mut full) = (Vec::new(), Vec::new());
    let mut seg_bytes = 0;
    for _ in 0..20 {
        let (a, b, n) = one_play(addr, &video.id, &cookie, &csrf)
            .await
            .expect("play");
        first.push(a.as_secs_f64() * 1000.0);
        full.push(b.as_secs_f64() * 1000.0);
        seg_bytes = n;
    }
    println!(
        "runs(ms): {}",
        first
            .iter()
            .map(|m| format!("{m:.1}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let (min, med, max) = stats(first);
    println!("first segment byte : min {min:.1} ms  median {med:.1} ms  worst {max:.1} ms");
    let (min, med, max) = stats(full);
    println!(
        "whole first segment: min {min:.1} ms  median {med:.1} ms  worst {max:.1} ms  ({seg_bytes} bytes, top quality)"
    );

    for viewers in [5usize, 50, 200] {
        let mut handles = Vec::new();
        for _ in 0..viewers {
            let (video, cookie, csrf) = (video.id.clone(), cookie.clone(), csrf.clone());
            handles.push(tokio::spawn(async move {
                one_play(addr, &video, &cookie, &csrf).await
            }));
        }
        let mut times = Vec::new();
        let mut refused = 0;
        for h in handles {
            match h.await.unwrap() {
                Ok((a, _, _)) => times.push(a.as_secs_f64() * 1000.0),
                Err(_) => refused += 1,
            }
        }
        let (min, med, max) = stats(times);
        println!(
            "{viewers:>3} viewers at once: refused {refused}; first segment byte min {min:.1} ms  median {med:.1} ms  worst {max:.1} ms"
        );
    }
    state.flush_usage().await;
    let u = db.usage().await.unwrap();
    println!(
        "\nusage recorded for the tenant: plays {}  bandwidth {:.1} MB  storage {:.1} MB",
        u.plays,
        u.bandwidth_bytes as f64 / 1e6,
        u.storage_bytes as f64 / 1e6
    );
    let _ = std::fs::remove_dir_all(&dir);
}
