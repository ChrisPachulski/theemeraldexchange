//! Boot smoke test for the single program: start `emerald` on temp folders
//! with nothing but a media folder, then walk the path a first viewer takes:
//! health, the owner claim with the printed code, a scanned title in the library API, the first bytes of a playable
//! stream, a clean stop, and a second start that reuses the same secrets and
//! the saved media folder.
//!
//! Needs ffmpeg + ffprobe on PATH (to make the sample film, and because the
//! server itself needs them). Without them the test SKIPs, as the transcoder's
//! real-ffmpeg suite does, unless EMERALD_SMOKE_REQUIRE_FFMPEG=1 (CI sets it
//! so a missing toolchain cannot silently turn the test off).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use emerald_fetch::InternalFetcher;

fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A 2-second H.264/AAC mp4 named the way a real library names a film.
fn make_film(media: &Path) {
    let dir = media.join("Movies").join("Smoke Signal (2020)");
    std::fs::create_dir_all(&dir).unwrap();
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=320x180:rate=24:duration=2")
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .args(["-c:a", "aac", "-movflags", "+faststart"])
        .arg(dir.join("Smoke Signal (2020).mp4"))
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "ffmpeg could not make the sample film");
}

struct Server {
    child: Child,
    base: String,
    log: PathBuf,
}

impl Server {
    /// Start emerald with a scrubbed environment: only PATH (for ffmpeg).
    /// No secret, no owner, no URL, no path is configured by hand.
    fn start(data: &Path, media: Option<&Path>, log: &Path) -> Server {
        let port = free_port();
        let out = std::fs::File::create(log).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_emerald"));
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .arg("--data")
            .arg(data)
            .args(["--bind", "127.0.0.1", "--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out);
        // Windows needs these to resolve DNS and temp folders at all.
        for key in ["SystemRoot", "TEMP", "TMP"] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        if let Some(media) = media {
            cmd.arg("--media").arg(media);
        }
        Server {
            child: cmd.spawn().expect("spawn emerald"),
            base: format!("http://127.0.0.1:{port}"),
            log: log.to_path_buf(),
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Ask for a graceful stop and return the exit status.
    fn stop(mut self) -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            let pid = self.child.id().to_string();
            let _ = Command::new("kill").args(["-TERM", &pid]).status();
        }
        #[cfg(not(unix))]
        {
            // No SIGTERM to send: the graceful path is Ctrl+C in a console.
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("emerald did not stop within 30s:\n{}", self.log());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn client(base: &str) -> InternalFetcher {
    InternalFetcher::builder()
        .timeout(Duration::from_secs(10))
        .origin(base)
        .build()
        .unwrap()
}

/// POST a sign-in body; the session cookie, or the refusal's status.
async fn session(
    http: &InternalFetcher,
    base: &str,
    path: &str,
    body: serde_json::Value,
) -> Result<String, u16> {
    let res = http
        .post(format!("{base}{path}"))
        .header("Origin", base)
        .json(&body)
        .send()
        .await
        .unwrap();
    if !res.status().is_success() {
        return Err(res.status().as_u16());
    }
    let cookie = res.headers()["set-cookie"].to_str().unwrap();
    Ok(cookie.split(';').next().unwrap().to_string())
}

async fn wait_for<T, F, Fut>(what: &str, server: &mut Server, limit: Duration, mut attempt: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let started = Instant::now();
    loop {
        if let Some(value) = attempt().await {
            return value;
        }
        if let Some(status) = server.child.try_wait().unwrap() {
            panic!("emerald exited ({status}) before {what}:\n{}", server.log());
        }
        if started.elapsed() > limit {
            panic!("{what} did not happen within {limit:?}:\n{}", server.log());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn healthy(http: &InternalFetcher, base: &str) -> Option<()> {
    let res = http.get(format!("{base}/api/health")).send().await.ok()?;
    res.status().is_success().then_some(())
}

async fn first_movie(
    http: &InternalFetcher,
    base: &str,
    cookie: &str,
) -> Option<serde_json::Value> {
    let res = http
        .get(format!("{base}/api/media/movies"))
        .header("Cookie", cookie)
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let body: serde_json::Value = res.json().await.ok()?;
    body["items"].as_array()?.first().cloned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boots_from_a_media_folder_alone_and_plays_a_film() {
    if !(have("ffmpeg") && have("ffprobe")) {
        if std::env::var("EMERALD_SMOKE_REQUIRE_FFMPEG").as_deref() == Ok("1") {
            panic!("ffmpeg/ffprobe are not on PATH and EMERALD_SMOKE_REQUIRE_FFMPEG=1");
        }
        eprintln!("SKIP: ffmpeg/ffprobe not on PATH");
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let (media, data) = (scratch.path().join("media"), scratch.path().join("data"));
    make_film(&media);
    // ── first start: only the media folder is given ──
    let mut server = Server::start(&data, Some(&media), &scratch.path().join("first.log"));
    let base = server.base.clone();
    let http = client(&base);
    wait_for("health", &mut server, Duration::from_secs(60), || {
        healthy(&http, &base)
    })
    .await;

    // The secrets were generated into the data folder, private to the user.
    let secrets_file = data.join("secrets.env");
    let secrets = std::fs::read_to_string(&secrets_file).unwrap();
    for name in emerald_contracts::firstrun::SECRET_NAMES {
        assert!(secrets.contains(&format!("{name}=")), "{name} missing");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&secrets_file)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "secrets.env must be 0600");
    }

    // Development builds can omit the UI. A packaged build cannot.
    let page = http.get(&base).send().await.unwrap();
    assert!(page.status().is_success());
    let html = page.text().await.unwrap();
    assert!(html.to_lowercase().contains("<!doctype html"));
    if option_env!("EMERALD_REQUIRE_WEB") == Some("1") {
        assert!(html.contains(r#"id="root""#) && html.contains(r#"type="module""#));
    }
    if let Some(release) = option_env!("EMERALD_BUILD_RELEASE") {
        let version: serde_json::Value = http
            .get(format!("{base}/api/version"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(version["release"], release);
        let cli = Command::new(env!("CARGO_BIN_EXE_emerald"))
            .arg("--version")
            .output()
            .unwrap();
        assert!(cli.status.success());
        assert_eq!(
            String::from_utf8(cli.stdout).unwrap().trim(),
            format!("emerald {release}")
        );
    }

    // Zero-config is not open access: with no owner yet everything is shut,
    // a wrong code opens nothing, and the code in the data folder does.
    let shut = http
        .get(format!("{base}/api/media/movies"))
        .send()
        .await
        .unwrap();
    assert_eq!(shut.status(), 503);
    let claim = |code: String| {
        let (http, base) = (http.clone(), base.clone());
        async move {
            let body = serde_json::json!({
                "code": code, "username": "robin", "password": "first long passphrase",
            });
            session(&http, &base, "/api/setup/claim", body).await
        }
    };
    let code = std::fs::read_to_string(data.join("claim-code")).unwrap();
    assert!(server.log().contains(code.trim()), "the code is printed");
    assert_eq!(claim("0000-0000".into()).await, Err(403));
    let cookie_header = claim(code.clone()).await.unwrap();
    assert_eq!(claim(code).await, Err(410), "claimed once, for good");
    assert!(!data.join("claim-code").exists());

    // Claimed: the library needs that session.
    let anonymous = http
        .get(format!("{base}/api/media/movies"))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);

    // The boot scan indexes the film without being asked.
    let movie = wait_for(
        "the scanned title",
        &mut server,
        Duration::from_secs(60),
        || first_movie(&http, &base, &cookie_header),
    )
    .await;
    assert_eq!(movie["title"], "Smoke Signal");
    assert_eq!(movie["year"], 2020);
    let id = movie["id"].as_i64().unwrap();

    // A browser that plays mp4/H.264 is granted direct play...
    let grant: serde_json::Value = http
        .post(format!("{base}/api/media/play/movie/{id}/grant"))
        .header("Cookie", &cookie_header)
        .header("Origin", &base)
        .json(&serde_json::json!({ "containers": ["mp4", "mov"], "video_codecs": ["h264"] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(grant["directPlay"], true, "{grant}");
    let stream_url = grant["streamUrl"].as_str().unwrap();

    // ...and the stream's first bytes are the film's own (an mp4 `ftyp` box).
    let stream = http
        .get(format!(
            "{base}{stream_url}?containers=mp4,mov&video_codecs=h264"
        ))
        .header("Cookie", &cookie_header)
        .header("Range", "bytes=0-4095")
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 206);
    let bytes = stream.bytes().await.unwrap();
    assert_eq!(bytes.len(), 4096);
    assert_eq!(&bytes[4..8], b"ftyp");

    // ── clean stop ──
    let status = server.stop();
    #[cfg(unix)]
    assert!(status.success(), "emerald exited {status} on SIGTERM");
    #[cfg(not(unix))]
    let _ = status;

    // ── second start: no --media (saved), the same secrets (old session works) ──
    let mut server = Server::start(&data, None, &scratch.path().join("second.log"));
    let base = server.base.clone();
    let http = client(&base);
    wait_for(
        "health after restart",
        &mut server,
        Duration::from_secs(60),
        || healthy(&http, &base),
    )
    .await;
    assert_eq!(std::fs::read_to_string(&secrets_file).unwrap(), secrets);
    let movie = wait_for(
        "the title after restart",
        &mut server,
        Duration::from_secs(60),
        || first_movie(&http, &base, &cookie_header),
    )
    .await;
    assert_eq!(movie["title"], "Smoke Signal");

    // ── forgotten password: reset from this machine while the server runs ──
    let out = Command::new(env!("CARGO_BIN_EXE_emerald"))
        .arg("--reset-password")
        .arg("--data")
        .arg(&data)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let fresh = text
        .strip_prefix("New password for robin: ")
        .and_then(|t| t.lines().next())
        .unwrap_or_else(|| panic!("unexpected output: {text}"));
    let login = |password: &str| {
        let body = serde_json::json!({ "username": "robin", "password": password });
        session(&http, &base, "/api/auth/local/login", body)
    };
    assert_eq!(login("first long passphrase").await, Err(401));
    let again = login(fresh).await.unwrap();
    assert!(first_movie(&http, &base, &again).await.is_some());
    server.stop();
}

#[test]
fn without_a_media_folder_and_no_terminal_it_says_what_to_type() {
    let scratch = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_emerald"))
        .env_remove("EMERALD_MEDIA")
        .arg("--data")
        .arg(scratch.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("emerald --media"), "{err}");
}
