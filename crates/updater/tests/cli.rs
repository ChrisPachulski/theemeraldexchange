//! The `emerald-updater` command, including REAL `kill -9`s of the process
//! (SIGKILL — no unwinding, no cleanup) at three different moments, each
//! followed by a fresh process that has to pick up the pieces.
#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use common::*;

const BIN: &str = env!("CARGO_BIN_EXE_emerald-updater");

struct Cli {
    root: PathBuf,
    rel: Release,
    inst: BinInstall,
}

impl Cli {
    fn new(tmp: &Path) -> Self {
        let rel = Release::new(&tmp.join("release"));
        let inst = BinInstall::new(tmp, "1.0.0");
        Self {
            root: tmp.to_path_buf(),
            rel,
            inst,
        }
    }

    /// Health = "the live binary is the expected version and not broken".
    fn real_health(&self) -> serde_json::Value {
        serde_json::json!([
            "sh",
            "-c",
            format!(
                "grep -q \"version=$EMERALD_EXPECTED_VERSION\" '{live}' && ! grep -q BROKEN '{live}'",
                live = self.inst.live().display()
            )
        ])
    }

    fn write_config(
        &self,
        health_cmd: serde_json::Value,
        restart_cmd: Option<serde_json::Value>,
    ) -> PathBuf {
        let key = base64::engine::general_purpose::STANDARD.encode(self.rel.signer.public().0);
        let mut driver = serde_json::json!({"type": "binary", "install_path": self.inst.live(), "target": TARGET});
        if let Some(r) = restart_cmd {
            driver["restart_cmd"] = r;
        }
        let cfg = serde_json::json!({
            "manifest_url": format!("file://{}", self.rel.manifest_path()),
            "public_keys": [key],
            "state_dir": self.inst.state_dir,
            "current_version": "1.0.0",
            "driver": driver,
            "health": {"command": health_cmd, "deadline_secs": 0.5, "interval_secs": 0.05},
        });
        let p = self.root.join("updater.json");
        fs::write(&p, serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();
        p
    }

    fn run(&self, cfg: &Path, cmd: &str) -> (i32, String) {
        let out = Command::new(BIN)
            .arg("--config")
            .arg(cfg)
            .arg(cmd)
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    /// Starts `apply`, waits until `marker` appears, then SIGKILLs it.
    fn apply_and_kill_at(&self, cfg: &Path, marker: &Path) {
        let mut child = Command::new(BIN)
            .arg("--config")
            .arg(cfg)
            .arg("apply")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let t0 = Instant::now();
        while !marker.exists() {
            assert!(
                t0.elapsed() < Duration::from_secs(20),
                "updater never reached {}",
                marker.display()
            );
            assert!(
                child.try_wait().unwrap().is_none(),
                "updater exited before reaching {}",
                marker.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap(); // SIGKILL
        let status = child.wait().unwrap();
        assert!(
            status.code().is_none(),
            "expected death by signal, got {status:?}"
        );
    }

    fn assert_bootable(&self, ctx: &str) {
        let live = fs::read(self.inst.live()).unwrap();
        assert!(
            live == binary_bytes("1.0.0", true)
                || live == binary_bytes("1.1.0", true)
                || live == binary_bytes("1.1.0", false),
            "{ctx}: live binary torn"
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(self.inst.live()).unwrap().permissions().mode() & 0o111,
            0o111,
            "{ctx}"
        );
    }
}

#[test]
fn check_apply_status_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let c = Cli::new(tmp.path());
    c.rel.publish("1.1.0", 1000, true);
    let cfg = c.write_config(c.real_health(), None);

    let (code, out) = c.run(&cfg, "check");
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("1.1.0 is available"), "{out}");

    let (code, out) = c.run(&cfg, "apply");
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("updated 1.0.0 -> 1.1.0"), "{out}");
    assert_eq!(
        fs::read(c.inst.live()).unwrap(),
        binary_bytes("1.1.0", true)
    );

    let (code, out) = c.run(&cfg, "status");
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("current:   1.1.0")
            && out.contains("previous:  1.0.0")
            && out.contains("floor:     1.1.0 @ 1000"),
        "{out}"
    );

    let (code, out) = c.run(&cfg, "rollback");
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        fs::read(c.inst.live()).unwrap(),
        binary_bytes("1.0.0", true)
    );
    let (_, out) = c.run(&cfg, "status");
    assert!(
        out.contains("current:   1.0.0") && out.contains("skipped:   1.1.0"),
        "{out}"
    );
}

#[test]
fn unhealthy_update_exits_3_after_going_back() {
    let tmp = tempfile::tempdir().unwrap();
    let c = Cli::new(tmp.path());
    c.rel.publish("1.1.0", 1000, false);
    let cfg = c.write_config(c.real_health(), None);
    let (code, out) = c.run(&cfg, "apply");
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("sent back"), "{out}");
    assert_eq!(
        fs::read(c.inst.live()).unwrap(),
        binary_bytes("1.0.0", true)
    );
}

#[test]
fn bad_signature_exits_1_and_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let c = Cli::new(tmp.path());
    let stranger = Signer::new();
    c.rel.publish_with(
        "1.1.0",
        1000,
        &binary_bytes("1.1.0", true),
        &compose_bytes("1.1.0", true),
        &stranger,
    );
    let cfg = c.write_config(c.real_health(), None);
    let (code, out) = c.run(&cfg, "apply");
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("signature"), "{out}");
    assert_eq!(
        fs::read(c.inst.live()).unwrap(),
        binary_bytes("1.0.0", true)
    );
}

#[test]
fn config_without_a_health_check_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let c = Cli::new(tmp.path());
    let cfg = c.write_config(serde_json::Value::Null, None);
    let (code, out) = c.run(&cfg, "apply");
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("health"), "{out}");
}

/// SIGKILL while the new version is live and being health-checked. The next
/// run finds it healthy and commits.
#[test]
fn sigkill_during_health_window_then_next_run_commits() {
    let tmp = tempfile::tempdir().unwrap();
    let c = Cli::new(tmp.path());
    c.rel.publish("1.1.0", 1000, true);
    let marker = tmp.path().join("in-health");
    let slow = serde_json::json!([
        "sh",
        "-c",
        format!("touch '{}'; sleep 2; exit 1", marker.display())
    ]);
    let cfg = c.write_config(slow, None);
    c.apply_and_kill_at(&cfg, &marker);
    c.assert_bootable("killed in health window");
    assert_eq!(
        fs::read(c.inst.live()).unwrap(),
        binary_bytes("1.1.0", true),
        "the switch had happened"
    );

    let cfg = c.write_config(c.real_health(), None);
    let (_, out) = c.run(&cfg, "status");
    assert!(out.contains("pending:   1.1.0 (Verifying)"), "{out}");
    let (code, out) = c.run(&cfg, "apply");
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("updated 1.0.0 -> 1.1.0"), "{out}");
    let (_, out) = c.run(&cfg, "status");
    assert!(
        out.contains("current:   1.1.0") && out.contains("pending:   (none)"),
        "{out}"
    );
}

/// Same kill, but the new version is broken: the next run must go back.
#[test]
fn sigkill_during_health_window_of_a_broken_version_then_next_run_goes_back() {
    let tmp = tempfile::tempdir().unwrap();
    let c = Cli::new(tmp.path());
    c.rel.publish("1.1.0", 1000, false);
    let marker = tmp.path().join("in-health");
    let slow = serde_json::json!([
        "sh",
        "-c",
        format!("touch '{}'; sleep 2; exit 1", marker.display())
    ]);
    let cfg = c.write_config(slow, None);
    c.apply_and_kill_at(&cfg, &marker);
    c.assert_bootable("killed in health window (broken version)");

    let cfg = c.write_config(c.real_health(), None);
    let (code, out) = c.run(&cfg, "apply");
    assert_eq!(code, 3, "{out}");
    assert_eq!(
        fs::read(c.inst.live()).unwrap(),
        binary_bytes("1.0.0", true),
        "previous version restored"
    );
    let (_, out) = c.run(&cfg, "status");
    assert!(
        out.contains("current:   1.0.0") && out.contains("skipped:   1.1.0"),
        "{out}"
    );
}

/// SIGKILL in the middle of the switch: the rename is done, the restart
/// command is still running, the journal still says "switching".
#[test]
fn sigkill_mid_switch_then_next_run_finishes() {
    let tmp = tempfile::tempdir().unwrap();
    let c = Cli::new(tmp.path());
    c.rel.publish("1.1.0", 1000, true);
    let marker = tmp.path().join("in-restart");
    let slow_restart =
        serde_json::json!(["sh", "-c", format!("touch '{}'; sleep 2", marker.display())]);
    let cfg = c.write_config(c.real_health(), Some(slow_restart));
    c.apply_and_kill_at(&cfg, &marker);
    c.assert_bootable("killed mid-switch");

    let restarted = tmp.path().join("restarted");
    let restart = serde_json::json!(["sh", "-c", format!("echo x >> '{}'", restarted.display())]);
    let cfg = c.write_config(c.real_health(), Some(restart));
    let (_, out) = c.run(&cfg, "status");
    assert!(out.contains("pending:   1.1.0 (Switching)"), "{out}");
    let (code, out) = c.run(&cfg, "apply");
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("updated 1.0.0 -> 1.1.0"), "{out}");
    assert_eq!(
        fs::read(c.inst.live()).unwrap(),
        binary_bytes("1.1.0", true)
    );
    assert_eq!(
        fs::read_to_string(&restarted).unwrap().lines().count(),
        1,
        "service restarted exactly once by the recovery"
    );
    assert_eq!(
        fs::read(c.inst.dir.join("emerald.previous")).unwrap(),
        binary_bytes("1.0.0", true),
        "go-back copy intact"
    );
}

/// SIGKILL while the artifact is still downloading (the "file" is a FIFO
/// nobody writes to). Nothing live has been touched; the next run installs.
#[test]
fn sigkill_mid_download_then_next_run_installs() {
    let tmp = tempfile::tempdir().unwrap();
    let c = Cli::new(tmp.path());
    c.rel.publish("1.1.0", 1000, true);
    let art = c.rel.dir.join(format!("emerald-{TARGET}"));
    let real = fs::read(&art).unwrap();
    fs::remove_file(&art).unwrap();
    assert!(Command::new("mkfifo").arg(&art).status().unwrap().success());
    let cfg = c.write_config(c.real_health(), None);

    let mut child = Command::new(BIN)
        .arg("--config")
        .arg(&cfg)
        .arg("apply")
        .spawn()
        .unwrap();
    // It blocks opening the FIFO; the staging dir appearing means it got there.
    let t0 = Instant::now();
    while !c.inst.state_dir.join("staging").exists() {
        assert!(t0.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        child.try_wait().unwrap().is_none(),
        "should be blocked in the download"
    );
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(
        fs::read(c.inst.live()).unwrap(),
        binary_bytes("1.0.0", true)
    );

    fs::remove_file(&art).unwrap();
    fs::write(&art, real).unwrap();
    let (code, out) = c.run(&cfg, "apply");
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        fs::read(c.inst.live()).unwrap(),
        binary_bytes("1.1.0", true)
    );
}
