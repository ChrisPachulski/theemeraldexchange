//! The command line: dry run writes nothing, a real run writes the three
//! files, and a second pass against the first plan changes nothing.

use std::path::PathBuf;
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("studio-mover-cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn mover() -> Command {
    Command::new(env!("CARGO_BIN_EXE_studio-mover"))
}

#[test]
fn dry_run_writes_nothing() {
    let out = scratch("dry");
    let run = mover()
        .args(["plan"])
        .arg(fixture("01_clean"))
        .args(["--tenant", "demo", "--dry-run", "--out"])
        .arg(&out)
        .output()
        .expect("run");
    assert!(run.status.success());
    let text = String::from_utf8_lossy(&run.stdout);
    assert!(text.contains("dry run: nothing written"), "{text}");
    assert!(text.contains("balanced"));
    assert!(!out.exists());
}

#[test]
fn plan_then_second_pass_is_all_unchanged() {
    let out1 = scratch("first");
    let out2 = scratch("second");
    let run = mover()
        .args(["plan"])
        .arg(fixture("01_clean"))
        .args(["--tenant", "demo", "--out"])
        .arg(&out1)
        .output()
        .expect("run");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    for f in ["import-plan.json", "move-report.json", "apply-ops.json"] {
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out1.join(f)).expect("written")).expect("json");
        assert!(v.is_object(), "{f}");
    }
    let run = mover()
        .args(["plan"])
        .arg(fixture("02_bom_mixed_newlines"))
        .args(["--tenant", "demo", "--previous"])
        .arg(out1.join("import-plan.json"))
        .arg("--out")
        .arg(&out2)
        .output()
        .expect("run");
    assert!(run.status.success());
    // The second fixture holds the same three members and no catalogue: the
    // people are unchanged, the catalogue of the first pass is listed absent.
    let ops: serde_json::Value =
        serde_json::from_slice(&std::fs::read(out2.join("apply-ops.json")).expect("written"))
            .expect("json");
    let people: Vec<&serde_json::Value> = ops["ops"]
        .as_array()
        .expect("ops")
        .iter()
        .filter(|o| o["kind"] == "member" || o["kind"] == "subscription")
        .collect();
    assert_eq!(people.len(), 6);
    assert!(
        people.iter().all(|o| o["change"] == "unchanged"),
        "{people:?}"
    );
    assert!(ops["summary"]["absent"].as_u64().expect("count") > 0);
    let _ = std::fs::remove_dir_all(&out1);
    let _ = std::fs::remove_dir_all(&out2);
}

#[test]
fn tenant_is_required() {
    let run = mover()
        .args(["plan"])
        .arg(fixture("01_clean"))
        .output()
        .expect("run");
    assert_eq!(run.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&run.stderr).contains("--tenant"));
}
