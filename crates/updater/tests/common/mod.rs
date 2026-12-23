//! Shared fixtures: a signing key, a release directory (served from disk or
//! over a loopback HTTP server), a fake binary install and a fake `docker`.
#![allow(dead_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use emerald_updater::driver::CommandRunner;
use emerald_updater::driver::binary::BinaryDriver;
use emerald_updater::driver::compose::ComposeDriver;
use emerald_updater::manifest::sha256_hex;
use emerald_updater::{Config, Error, FailPoints, PublicKey, Updater, UrlSource, Version};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};

pub const TARGET: &str = "x86_64-unknown-linux-gnu";

pub struct Signer {
    pair: Ed25519KeyPair,
}

impl Signer {
    pub fn new() -> Self {
        let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Self {
            pair: Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap(),
        }
    }
    pub fn public(&self) -> PublicKey {
        let mut k = [0u8; 32];
        k.copy_from_slice(self.pair.public_key().as_ref());
        PublicKey(k)
    }
    pub fn sign(&self, bytes: &[u8]) -> String {
        B64.encode(self.pair.sign(bytes).as_ref())
    }
}

/// What a fake binary of `version` looks like. `healthy=false` builds one
/// that never answers health.
pub fn binary_bytes(version: &str, healthy: bool) -> Vec<u8> {
    format!(
        "#!/bin/sh\n# emerald version={version}\n{}\n",
        if healthy {
            "exit 0"
        } else {
            "# BROKEN\nexit 1"
        }
    )
    .into_bytes()
}

pub fn compose_bytes(version: &str, healthy: bool) -> Vec<u8> {
    format!(
        "# emerald version={version}{}\nservices:\n  backend:\n    image: registry.invalid/emerald-backend@sha256:{}\n  media-core:\n    image: \"registry.invalid/emerald-media-core@sha256:{}\"\n",
        if healthy { "" } else { " BROKEN" },
        sha256_hex(format!("backend-{version}").as_bytes()),
        sha256_hex(format!("media-{version}").as_bytes()),
    )
    .into_bytes()
}

pub const ONE_FILE: &str = "docker-compose.one.yml";

/// The one-container file of the same release: same version, other content.
pub fn one_container(compose: &[u8]) -> Vec<u8> {
    [compose, b"# one container\n"].concat()
}

/// "Is `content` a healthy install of `expected`?" — the fake health rule.
pub fn content_healthy(content: &str, expected: &Version) -> bool {
    let tag = format!("version={expected}");
    content
        .lines()
        .any(|l| l.split_whitespace().any(|w| w == tag))
        && !content.contains("BROKEN")
}

/// A directory laid out like a published release.
pub struct Release {
    pub dir: PathBuf,
    pub signer: Signer,
}

impl Release {
    pub fn new(dir: &Path) -> Self {
        fs::create_dir_all(dir).unwrap();
        Self {
            dir: dir.to_path_buf(),
            signer: Signer::new(),
        }
    }

    pub fn manifest_path(&self) -> String {
        self.dir
            .join("release-manifest.json")
            .to_string_lossy()
            .into_owned()
    }

    /// Publishes `version` with a binary and a compose artifact.
    pub fn publish(&self, version: &str, released_at: u64, healthy: bool) {
        self.publish_with(
            version,
            released_at,
            &binary_bytes(version, healthy),
            &compose_bytes(version, healthy),
            &self.signer,
        );
    }

    pub fn publish_with(
        &self,
        version: &str,
        released_at: u64,
        binary: &[u8],
        compose: &[u8],
        signer: &Signer,
    ) {
        let bin_name = format!("emerald-{TARGET}");
        fs::write(self.dir.join(&bin_name), binary).unwrap();
        fs::write(self.dir.join("docker-compose.yml"), compose).unwrap();
        let one = one_container(compose);
        fs::write(self.dir.join(ONE_FILE), &one).unwrap();
        let manifest = serde_json::json!({
            "schema": 1,
            "product": "emerald",
            "version": version,
            "released_at": released_at,
            "git_sha": "0000000",
            "artifacts": [
                {"name": bin_name, "kind": "binary", "target": TARGET, "sha256": sha256_hex(binary), "size": binary.len()},
                {"name": "docker-compose.yml", "kind": "compose", "sha256": sha256_hex(compose), "size": compose.len()},
                {"name": ONE_FILE, "kind": "compose", "sha256": sha256_hex(&one), "size": one.len()},
            ],
            "images": [],
        });
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        fs::write(self.dir.join("release-manifest.json"), &bytes).unwrap();
        fs::write(
            self.dir.join("release-manifest.json.sig"),
            signer.sign(&bytes),
        )
        .unwrap();
    }
}

/// Minimal loopback HTTP/1.1 file server over `dir` (GET only).
pub fn serve_dir(dir: PathBuf) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let dir = dir.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let mut req = Vec::new();
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&req);
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .trim_start_matches('/')
                    .to_string();
                let resp = match fs::read(dir.join(&path)) {
                    Ok(body) if !path.contains("..") => {
                        let mut r = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        r.extend_from_slice(&body);
                        r
                    }
                    _ => {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    }
                };
                let _ = s.write_all(&resp);
            });
        }
    });
    format!("http://{addr}")
}

/// A fake binary install directory.
pub struct BinInstall {
    pub dir: PathBuf,
    pub state_dir: PathBuf,
}

impl BinInstall {
    pub fn new(root: &Path, version: &str) -> Self {
        let dir = root.join("opt");
        fs::create_dir_all(&dir).unwrap();
        let me = Self {
            dir,
            state_dir: root.join("state"),
        };
        fs::write(me.live(), binary_bytes(version, true)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(me.live(), fs::Permissions::from_mode(0o755)).unwrap();
        }
        me
    }
    pub fn live(&self) -> PathBuf {
        self.dir.join("emerald")
    }
    pub fn live_text(&self) -> String {
        fs::read_to_string(self.live()).unwrap()
    }

    pub fn updater(
        &self,
        manifest_url: &str,
        key: PublicKey,
        current: &str,
        fp: FailPoints,
    ) -> Result<Updater, Error> {
        let mut cfg = Config::new(manifest_url, &self.state_dir, vec![key]);
        cfg.current_version = Some(current.to_string());
        cfg.health_deadline = Duration::from_millis(120);
        cfg.health_interval = Duration::from_millis(15);
        let live = self.live();
        let driver = BinaryDriver::new(self.live(), TARGET).with_failpoints(fp.clone());
        let health = move |v: &Version| {
            fs::read_to_string(&live)
                .map(|c| content_healthy(&c, v))
                .unwrap_or(false)
        };
        Ok(Updater::new(
            cfg,
            Box::new(driver),
            Box::new(UrlSource::default()),
            Box::new(health),
        )?
        .with_failpoints(fp))
    }
}

/// Stands in for `docker compose`: records every call, can be told to fail
/// calls containing a word, and "runs" whatever compose file is live at `up`.
#[derive(Default)]
pub struct FakeDocker {
    pub calls: Mutex<Vec<String>>,
    pub fail_on: Mutex<Vec<String>>,
    /// Content of the compose file the "stack" was last brought up from.
    pub running: Mutex<Option<String>>,
}

impl FakeDocker {
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    pub fn fail_on(&self, word: &str) {
        self.fail_on.lock().unwrap().push(word.to_string());
    }
    pub fn clear_failures(&self) {
        self.fail_on.lock().unwrap().clear();
    }
    pub fn running(&self) -> Option<String> {
        self.running.lock().unwrap().clone()
    }
}

impl CommandRunner for FakeDocker {
    fn run(&self, argv: &[String], cwd: &Path) -> emerald_updater::Result<()> {
        let line = argv.join(" ");
        self.calls.lock().unwrap().push(line.clone());
        if self
            .fail_on
            .lock()
            .unwrap()
            .iter()
            .any(|w| argv.iter().any(|a| a == w))
        {
            return Err(Error::Driver(format!("`{line}` exited with 1 (fake)")));
        }
        if argv.iter().any(|a| a == "up") {
            // As `docker compose` does: the -f file, else the default name.
            let file = argv
                .iter()
                .position(|a| a == "-f")
                .map_or("docker-compose.yml", |i| argv[i + 1].as_str());
            let live = fs::read_to_string(cwd.join(file)).ok();
            *self.running.lock().unwrap() = live;
        }
        Ok(())
    }
}

pub struct ComposeInstall {
    pub file: &'static str,
    pub dir: PathBuf,
    pub state_dir: PathBuf,
    pub docker: Arc<FakeDocker>,
}

impl ComposeInstall {
    pub fn new(root: &Path, version: &str) -> Self {
        Self::with(root, "docker-compose.yml", compose_bytes(version, true))
    }
    /// The one-container install.
    pub fn one(root: &Path, version: &str) -> Self {
        Self::with(root, ONE_FILE, one_container(&compose_bytes(version, true)))
    }
    fn with(root: &Path, file: &'static str, text: Vec<u8>) -> Self {
        let dir = root.join("bundle");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(file), &text).unwrap();
        let docker = Arc::new(FakeDocker::default());
        *docker.running.lock().unwrap() = Some(String::from_utf8(text).unwrap());
        Self {
            file,
            dir,
            state_dir: root.join("state"),
            docker,
        }
    }
    pub fn live_text(&self) -> String {
        fs::read_to_string(self.dir.join(self.file)).unwrap()
    }

    pub fn updater(
        &self,
        manifest_url: &str,
        key: PublicKey,
        current: &str,
        fp: FailPoints,
    ) -> Result<Updater, Error> {
        let mut cfg = Config::new(manifest_url, &self.state_dir, vec![key]);
        cfg.current_version = Some(current.to_string());
        cfg.health_deadline = Duration::from_millis(120);
        cfg.health_interval = Duration::from_millis(15);
        let driver = ComposeDriver::detect(&self.dir)?
            .with_runner(self.docker.clone())
            .with_failpoints(fp.clone());
        let docker = self.docker.clone();
        // Health asks the RUNNING stack, not the file on disk.
        let health = move |v: &Version| {
            docker
                .running()
                .map(|c| content_healthy(&c, v))
                .unwrap_or(false)
        };
        Ok(Updater::new(
            cfg,
            Box::new(driver),
            Box::new(UrlSource::default()),
            Box::new(health),
        )?
        .with_failpoints(fp))
    }
}
