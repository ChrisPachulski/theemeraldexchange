//! `eex-release-smoke` — the client half of `scripts/release/smoke.sh`.
//!
//!   eex-release-smoke check --gateway URL --media-core URL --env-file .env
//!       --sample FILE --title TEXT [--expect-release vX.Y.Z] [--timeout SECS]
//!
//! Against a bundle that was just installed and started it proves, in order:
//!
//!   1. the gateway answers `/api/health`;
//!   2. `/api/version` reports the release that was built — healthy but
//!      serving another build is a failure, not a pass;
//!   3. the web app is served same-origin;
//!   4. media-core SCANNED the sample title (asked the way the gateway asks:
//!      an internal-principal token minted from the bundle's own secret);
//!   5. STREAM BYTES come back for it and are the sample file's bytes.
//!
//! Exit 0 only if all five hold. Each step prints one line.
//!
//!   eex-release-smoke stub --port N [--release R]
//!
//! A stand-in service answering the health/version endpoints, used only to
//! rehearse the smoke harness on machines that cannot pull the real images.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use emerald_contracts::internal_principal::{InternalClaims, encrypt_with_secret};

type Res<T> = Result<T, String>;

struct Args(Vec<String>);

impl Args {
    fn get(&self, name: &str) -> Option<String> {
        self.0
            .iter()
            .position(|a| a == name)
            .and_then(|i| self.0.get(i + 1))
            .cloned()
    }
    fn need(&self, name: &str) -> Res<String> {
        self.get(name).ok_or_else(|| format!("missing {name}"))
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build()
        .into()
}

/// (status, body up to `limit` bytes)
fn get(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(&str, String)],
    limit: u64,
) -> Res<(u16, Vec<u8>)> {
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.header(*k, v.as_str());
    }
    let resp = req.call().map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let mut body = Vec::new();
    resp.into_body()
        .into_reader()
        .take(limit)
        .read_to_end(&mut body)
        .map_err(|e| e.to_string())?;
    Ok((status, body))
}

fn env_value(path: &str, key: &str) -> Res<String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    text.lines()
        .rev()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .map(|v| v.trim().trim_matches('"').to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{key} not set in {path}"))
}

fn principal(secret: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let claims = InternalClaims {
        iss: "eex".into(),
        sub: "local:release-smoke".into(),
        role: "admin".into(),
        auth_mode: "session".into(),
        server_id: "release-smoke".into(),
        device_id: None,
        req_id: format!("release-smoke-{now}"),
        iat: now,
        exp: now + 60,
    };
    encrypt_with_secret(secret.as_bytes(), &claims)
}

/// Depth-first search for an object with a matching "title"; returns its id.
fn find_title(v: &serde_json::Value, needle: &str) -> Option<i64> {
    match v {
        serde_json::Value::Object(m) => {
            if let (Some(t), Some(id)) = (
                m.get("title").and_then(|t| t.as_str()),
                m.get("id").and_then(|i| i.as_i64()),
            ) && t.to_lowercase().contains(needle)
            {
                return Some(id);
            }
            m.values().find_map(|x| find_title(x, needle))
        }
        serde_json::Value::Array(a) => a.iter().find_map(|x| find_title(x, needle)),
        _ => None,
    }
}

fn until<T>(deadline: Instant, what: &str, mut f: impl FnMut() -> Res<T>) -> Res<T> {
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if Instant::now() >= deadline => return Err(format!("{what}: {e}")),
            Err(_) => std::thread::sleep(Duration::from_secs(2)),
        }
    }
}

fn check(args: &Args) -> Res<()> {
    let gateway = args.need("--gateway")?;
    let media = args.need("--media-core")?;
    let env_file = args.need("--env-file")?;
    let sample = args.need("--sample")?;
    let title = args.need("--title")?.to_lowercase();
    let expect = args.get("--expect-release");
    let timeout: u64 = args
        .get("--timeout")
        .and_then(|s| s.parse().ok())
        .unwrap_or(180);
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let a = agent();

    until(deadline, "gateway /api/health", || {
        let (st, body) = get(&a, &format!("{gateway}/api/health"), &[], 65536)?;
        let v: serde_json::Value =
            serde_json::from_slice(&body).map_err(|e| format!("HTTP {st}, not JSON: {e}"))?;
        (st == 200 && v["ok"] == true)
            .then_some(())
            .ok_or(format!("HTTP {st} {v}"))
    })?;
    println!("[smoke] health      ok");

    let (st, body) = get(&a, &format!("{gateway}/api/version"), &[], 65536)?;
    let v: serde_json::Value =
        serde_json::from_slice(&body).map_err(|e| format!("/api/version HTTP {st}: {e}"))?;
    let release = v["release"].as_str().unwrap_or("").to_string();
    if let Some(want) = &expect
        && &release != want
    {
        return Err(format!(
            "/api/version reports release {release:?}, the bundle is {want:?} — the stack is up but serving another build"
        ));
    }
    println!("[smoke] version     ok   release={release}");

    let (st, body) = get(&a, &format!("{gateway}/"), &[], 1 << 20)?;
    if st != 200
        || !String::from_utf8_lossy(&body)
            .to_lowercase()
            .contains("<!doctype html")
    {
        return Err(format!("web app not served at / (HTTP {st})"));
    }
    println!("[smoke] web app     ok");

    let secret = env_value(&env_file, "INTERNAL_PRINCIPAL_SECRET")?;
    let auth = |s: &str| vec![("Authorization", format!("Bearer {}", principal(s)))];
    // Ask for a scan (the boot scan may already be running; either is fine).
    let _ = a
        .post(&format!("{media}/api/media/scan"))
        .header("Authorization", &format!("Bearer {}", principal(&secret)))
        .send_empty();
    let id = until(
        deadline,
        "sample title never appeared in the library",
        || {
            let (st, body) = get(
                &a,
                &format!("{media}/api/media/movies"),
                &auth(&secret),
                8 << 20,
            )?;
            if st != 200 {
                return Err(format!(
                    "/api/media/movies HTTP {st}: {}",
                    String::from_utf8_lossy(&body[..body.len().min(200)])
                ));
            }
            let v: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
            find_title(&v, &title).ok_or_else(|| "not in /api/media/movies yet".to_string())
        },
    )?;
    println!("[smoke] scan        ok   movie id {id}");

    let want = std::fs::read(&sample).map_err(|e| format!("{sample}: {e}"))?;
    let n = want.len().min(65536);
    let mut headers = auth(&secret);
    headers.push(("Range", format!("bytes=0-{}", n - 1)));
    let (st, got) = get(
        &a,
        &format!("{media}/api/media/stream/movie/{id}"),
        &headers,
        n as u64,
    )?;
    if !(st == 200 || st == 206) {
        return Err(format!(
            "stream HTTP {st}: {}",
            String::from_utf8_lossy(&got[..got.len().min(200)])
        ));
    }
    if got.len() != n || got[..] != want[..n] {
        return Err(format!(
            "stream returned {} bytes that are not the sample file's first {n}",
            got.len()
        ));
    }
    println!("[smoke] stream      ok   {n} bytes, identical to the sample file");
    Ok(())
}

/// Stand-in service for rehearsals: 200 JSON on every GET; `/api/version`
/// reports `--release`; `/` is a minimal HTML page.
fn stub(args: &Args) -> Res<()> {
    let port: u16 = args
        .need("--port")?
        .parse()
        .map_err(|_| "bad --port".to_string())?;
    let release = args
        .get("--release")
        .or_else(|| std::env::var("EEX_RELEASE").ok())
        .unwrap_or_else(|| "dev".into());
    let listener = TcpListener::bind(("0.0.0.0", port)).map_err(|e| e.to_string())?;
    for stream in listener.incoming() {
        let Ok(mut s) = stream else { continue };
        let release = release.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let line = String::from_utf8_lossy(&buf[..n]);
            let path = line.split_whitespace().nth(1).unwrap_or("/");
            let (ctype, body) = if path == "/" {
                (
                    "text/html",
                    "<!doctype html><title>stub</title>".to_string(),
                )
            } else if path.starts_with("/api/version") {
                ("application/json", format!("{{\"release\":\"{release}\"}}"))
            } else {
                ("application/json", "{\"ok\":true}".to_string())
            };
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
    }
    Ok(())
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = Args(argv.clone());
    let res = match argv.first().map(String::as_str) {
        Some("check") => check(&args),
        Some("stub") => stub(&args),
        _ => Err("usage: eex-release-smoke check|stub …  (see the header of crates/release-smoke/src/main.rs)".into()),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[smoke] FAILED: {e}");
            ExitCode::from(1)
        }
    }
}
