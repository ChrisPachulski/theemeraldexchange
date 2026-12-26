//! `eex-release-smoke` — the client half of `scripts/release/smoke.sh`.
//!
//!   eex-release-smoke check --gateway URL --claim-code CODE
//!       --sample FILE --title TEXT [--expect-release vX.Y.Z] [--timeout SECS]
//!   eex-release-smoke web --gateway URL [--expect-release vX.Y.Z] [--timeout SECS]
//!       Stop after the web app check. Leave a fresh install unclaimed.
//!
//! Against a bundle that was just installed and started it proves, in order,
//! using nothing but the public port and the claim code a household has:
//!
//!   1. the gateway answers `/api/health`;
//!   2. `/api/version` reports the release that was built — healthy but
//!      serving another build is a failure, not a pass;
//!   3. the web app is served same-origin;
//!   4. the library is shut before anyone has claimed the server;
//!   5. the claim code makes the owner, once;
//!   6. the sample title was SCANNED into the owner's library;
//!   7. STREAM BYTES come back for it and are the sample file's bytes.
//!
//! Exit 0 only if all hold. Each step prints one line.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use emerald_fetch::InternalFetcher;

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

/// The bundle's one public port, and nothing else.
struct Agent {
    rt: tokio::runtime::Runtime,
    http: InternalFetcher,
}

fn agent(gateway: &str) -> Res<Agent> {
    Ok(Agent {
        rt: tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?,
        http: InternalFetcher::builder()
            .timeout(Duration::from_secs(20))
            .origin(gateway)
            .build()
            .map_err(|e| e.to_string())?,
    })
}

/// (status, body up to `limit` bytes)
fn get(agent: &Agent, url: &str, headers: &[(&str, String)], limit: usize) -> Res<(u16, Vec<u8>)> {
    let mut req = agent.http.get(url);
    for (k, v) in headers {
        req = req.header(*k, v.as_str());
    }
    agent.rt.block_on(async {
        let mut resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let mut body = Vec::new();
        while body.len() < limit
            && let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())?
        {
            body.extend_from_slice(&chunk);
        }
        body.truncate(limit);
        Ok((status, body))
    })
}

/// Vite emits a module under /assets/. Only fetch that local path, never a
/// URL supplied by an arbitrary document. The development notice is HTML too.
fn check_web(a: &Agent, gateway: &str) -> Res<()> {
    let (st, body) = get(a, &format!("{gateway}/"), &[], 1 << 20)?;
    let html = String::from_utf8_lossy(&body);
    if st != 200 || !html.contains(r#"<div id="root""#) {
        return Err(format!("web app mount missing at / (HTTP {st})"));
    }
    let src = html
        .split("<script ")
        .skip(1)
        .find_map(|tag| {
            let tag = tag.split_once('>')?.0;
            if !tag.contains(r#"type="module""#) {
                return None;
            }
            let src = tag.split_once(r#" src=""#)?.1.split_once('"')?.0;
            let name = src.strip_prefix("/assets/")?;
            (name.ends_with(".js") && !name.contains('/')).then_some(src)
        })
        .ok_or("web app has no local entry module")?;
    let url = format!("{gateway}{src}");
    let mut response =
        a.rt.block_on(a.http.get(url).send())
            .map_err(|e| format!("{src}: {e}"))?;
    let st = response.status().as_u16();
    let mime = response
        .headers()
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    if st != 200 || !matches!(mime, "application/javascript" | "text/javascript") {
        return Err(format!("{src} is not JavaScript (HTTP {st}, {mime:?})"));
    }
    let chunk =
        a.rt.block_on(response.chunk())
            .map_err(|e| format!("{src}: {e}"))?;
    if chunk.is_none_or(|b| b.trim_ascii_start().first().is_none_or(|c| *c == b'<')) {
        return Err(format!("{src} is empty or returned HTML"));
    }
    println!("[smoke] web app     ok   {src}");
    Ok(())
}

/// Claim the server: the session cookie, or the refusal's status.
fn claim(agent: &Agent, gateway: &str, code: &str) -> Res<Result<String, u16>> {
    let body = serde_json::json!({
        "code": code, "username": "release-smoke", "password": "a throwaway passphrase",
    });
    let req = agent
        .http
        .post(format!("{gateway}/api/setup/claim"))
        .header("Origin", gateway)
        .json(&body);
    let resp = agent.rt.block_on(req.send()).map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Ok(Err(resp.status().as_u16()));
    }
    resp.headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|c| Ok(c.to_string()))
        .ok_or_else(|| "the claim set no session cookie".into())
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

fn check(args: &Args, web_only: bool) -> Res<()> {
    let gateway = args.need("--gateway")?;
    let expect = args.get("--expect-release");
    let timeout: u64 = args
        .get("--timeout")
        .and_then(|s| s.parse().ok())
        .unwrap_or(180);
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let a = agent(&gateway)?;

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
    if st != 200 || release.is_empty() {
        return Err(format!(
            "/api/version missing release or not successful (HTTP {st})"
        ));
    }
    if let Some(want) = &expect
        && &release != want
    {
        return Err(format!(
            "/api/version reports release {release:?}, the bundle is {want:?} — the stack is up but serving another build"
        ));
    }
    println!("[smoke] version     ok   release={release}");

    check_web(&a, &gateway)?;
    if web_only {
        return Ok(());
    }

    let code = args.need("--claim-code")?;
    let sample = args.need("--sample")?;
    let title = args.need("--title")?.to_lowercase();
    let library = format!("{gateway}/api/media/movies");
    let (st, _) = get(&a, &library, &[], 65536)?;
    if st != 503 {
        return Err(format!(
            "an unclaimed server answered the library with HTTP {st}, not 503"
        ));
    }
    let cookie = claim(&a, &gateway, &code)?
        .map_err(|st| format!("the claim code was refused: HTTP {st}"))?;
    if let Err(410) = claim(&a, &gateway, &code)? {
    } else {
        return Err("the server could be claimed a second time".into());
    }
    println!("[smoke] claim       ok   shut before, one owner after");
    let auth = [("Cookie", cookie)];

    let id = until(
        deadline,
        "sample title never appeared in the library",
        || {
            let (st, body) = get(&a, &library, &auth, 8 << 20)?;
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
    let mut headers = auth.to_vec();
    headers.push(("Range", format!("bytes=0-{}", n - 1)));
    let (st, got) = get(
        &a,
        &format!("{gateway}/api/media/stream/movie/{id}?containers=mp4,mov&video_codecs=h264"),
        &headers,
        n,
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

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = Args(argv.clone());
    let res = match argv.first().map(String::as_str) {
        Some("check") => check(&args, false),
        Some("web") => check(&args, true),
        _ => Err("usage: eex-release-smoke check|web …  (see the header of crates/release-smoke/src/main.rs)".into()),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[smoke] FAILED: {e}");
            ExitCode::from(1)
        }
    }
}
