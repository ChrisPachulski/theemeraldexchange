//! Every outbound request and socket goes through this crate. This scans the
//! workspace's Rust sources and manifests and fails on any other way out, so a
//! new unchecked fetch cannot land quietly. `cargo test --workspace` runs it.

use std::path::{Path, PathBuf};

/// Whole files compiled only for tests, talking to their own listeners.
const TEST_FILES: &[&str] = &[
    "gateway/src/ingress/tests.rs",
    "gateway/src/playback_probe_test.rs",
    "gateway/src/proxy/goldens.rs",
    "gateway/tests/security_matrix/sidecars_process.rs",
    "iptv/src/tuner/testsupport.rs",
    "iptv/src/tuner/tests.rs",
    // The software tuner is a development tool that is never deployed: it
    // answers discovery, and its tests talk to it.
    "softtuner/src/server.rs",
    "softtuner/tests/tuner.rs",
];

/// Single lines inside `#[cfg(test)]` modules: (file, exact trimmed line).
const TEST_LINES: &[(&str, &str)] = &[(
    "iptv/src/egress.rs",
    "let mut s = TcpStream::connect(proxy).await.unwrap();",
)];

/// Crates that may name reqwest in a manifest: this one builds the clients;
/// the gateway uses its URL and response types.
const REQWEST_MANIFESTS: &[&str] = &["fetch", "gateway"];

/// Ways out that need no knowledge of what the code does with them.
const FORBIDDEN: &[&str] = &[
    "reqwest::Client",
    "reqwest::ClientBuilder",
    "reqwest::blocking",
    "reqwest::get",
    "reqwest::dns",
    "hyper::client",
    "hyper_util::client",
    "TcpStream::connect",
    "TcpSocket",
    "UnixStream::connect",
    "UdpSocket",
    "ureq::",
    "isahc::",
    "tokio_tungstenite::",
];

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .into()
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                walk(&path, out);
            }
        } else if name.ends_with(".rs") || name == "Cargo.toml" {
            out.push(path);
        }
    }
}

/// The offence on one source line, if any. Comments do not count; whitespace
/// does not hide a path.
fn offence(line: &str) -> Option<String> {
    let code = line.split("//").next().unwrap_or("");
    let squeezed: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    if let Some(hit) = FORBIDDEN.iter().find(|f| squeezed.contains(**f)) {
        return Some(hit.to_string());
    }
    // `use reqwest::{Client, ..}`, `use reqwest::*`, `use reqwest as r`,
    // `use tokio::net::TcpStream as T`: names the paths above would miss.
    let import = code
        .trim_start()
        .trim_start_matches("pub ")
        .starts_with("use ")
        || squeezed.starts_with("externcrate");
    if import && code.contains("reqwest") {
        let aliased = squeezed.contains("reqwestas") || squeezed.contains("reqwest;");
        let named = code
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '*')
            .any(|w| {
                matches!(
                    w,
                    "Client" | "ClientBuilder" | "blocking" | "get" | "self" | "*"
                )
            });
        if aliased || named {
            return Some("a reqwest import that can build a client".into());
        }
    }
    (import && squeezed.contains("TcpStreamas")).then(|| "an aliased TcpStream".into())
}

/// Source lines with a multi-line `use` joined onto its first, so its names
/// are seen.
fn statements(source: &str) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut open = false;
    for (i, line) in source.lines().enumerate() {
        let code = line.split("//").next().unwrap_or("");
        if open {
            let last = out.last_mut().unwrap();
            last.1.push(' ');
            last.1.push_str(code.trim());
        } else {
            out.push((i + 1, line.trim().to_string()));
            open = code
                .trim_start()
                .trim_start_matches("pub ")
                .starts_with("use ");
        }
        if code.contains(';') {
            open = false;
        }
    }
    out
}

#[test]
fn nothing_outside_the_fetcher_opens_a_connection() {
    let root = crates_dir();
    let mut files = Vec::new();
    walk(&root, &mut files);
    assert!(files.len() > 100, "the scan found the workspace");
    let mut found = Vec::new();
    let mut unused: Vec<String> = TEST_FILES.iter().map(|f| f.to_string()).collect();
    unused.extend(TEST_LINES.iter().map(|(f, _)| f.to_string()));

    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let krate = rel.split('/').next().unwrap();
        let source = std::fs::read_to_string(&path).unwrap();
        if rel.ends_with("Cargo.toml") {
            manifest(krate, &source, &mut found);
            continue;
        }
        if krate == "fetch" {
            continue;
        }
        for (line, text) in statements(&source) {
            let Some(what) = offence(&text) else { continue };
            let allowed = TEST_FILES.contains(&rel.as_str())
                || TEST_LINES.iter().any(|(f, l)| *f == rel && *l == text);
            if allowed {
                unused.retain(|f| *f != rel);
            } else {
                found.push(format!("crates/{rel}:{line}: {what}: {text}"));
            }
        }
    }
    assert!(
        found.is_empty(),
        "outbound connections must go through emerald_fetch::{{PublicFetcher, InternalFetcher, \
         tcp}} (see crates/fetch/src/lib.rs):\n{}",
        found.join("\n")
    );
    assert!(unused.is_empty(), "stale allow-list entries: {unused:?}");
}

fn manifest(krate: &str, toml: &str, found: &mut Vec<String>) {
    let mut section = "";
    for line in toml.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line;
        }
        let dep = line.split(['=', '.']).next().unwrap_or("").trim();
        if matches!(
            dep,
            "ureq" | "isahc" | "hyper" | "hyper-util" | "awc" | "attohttpc" | "curl"
        ) || dep == "reqwest" && !REQWEST_MANIFESTS.contains(&krate)
        {
            found.push(format!("crates/{krate}/Cargo.toml: depends on {dep}"));
        }
        // A renamed dependency would hide it from the source scan.
        if line.contains("package = \"reqwest\"") {
            found.push(format!("crates/{krate}/Cargo.toml: renames reqwest"));
        }
        // The seams make a loopback listener count as public: tests only.
        if line.contains("test-seams") && krate != "fetch" && section != "[dev-dependencies]" {
            found.push(format!(
                "crates/{krate}/Cargo.toml: test-seams in {section}"
            ));
        }
    }
}

#[test]
fn the_scan_sees_each_way_around_it() {
    for bad in [
        "let c = reqwest::Client::new();",
        "let c = reqwest::ClientBuilder::new();",
        "reqwest::get(url).await",
        "reqwest :: Client :: builder()",
        "reqwest::blocking::Client::new()",
        "let s = tokio::net::TcpStream::connect((host, port)).await?;",
        "std::net::TcpStream::connect_timeout(&a, t)",
        "use reqwest::{Client, Url};",
        "use reqwest::{\n    Url,\n    Client as C,\n};",
        "pub use reqwest::*;",
        "use reqwest as http;",
        "use reqwest;",
        "extern crate reqwest;",
        "use tokio::net::TcpStream as S;",
        "hyper_util::client::legacy::Client::builder(e)",
    ] {
        assert!(
            statements(bad).iter().any(|(_, s)| offence(s).is_some()),
            "missed: {bad}"
        );
    }
    for fine in [
        "use reqwest::Url;",
        "use reqwest::{Response, Url, header};",
        "// reqwest::Client is not used here",
        "use tokio::net::{TcpListener, TcpStream};",
        "let u = reqwest::Url::parse(x);",
        "emerald_fetch::InternalFetcher::builder()",
    ] {
        assert!(
            statements(fine).iter().all(|(_, s)| offence(s).is_none()),
            "false alarm: {fine}"
        );
    }
    let mut found = Vec::new();
    manifest("iptv", "[dependencies]\nreqwest = \"0.12\"", &mut found);
    manifest(
        "iptv",
        "[dependencies]\nemerald-fetch = { path = \"../fetch\", features = [\"test-seams\"] }",
        &mut found,
    );
    assert_eq!(found.len(), 2, "{found:?}");
}
