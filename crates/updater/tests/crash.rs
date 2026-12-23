//! Crash safety: a simulated `kill -9` between EVERY two durable steps — of
//! the update, and then again of the recovery that follows — must leave a
//! complete, bootable install that the next run finishes or undoes.
//!
//! The list of crash points is not hand-written: a clean run records every
//! point it passes, and the tests then crash at each index in turn.

mod common;

use std::fs;

use common::*;
use emerald_updater::{Error, FailPoints, Outcome, Updater};

/// The install must be bootable at ANY instant: the live path holds exactly
/// the old or the new artifact, complete and executable.
fn assert_bin_bootable(inst: &BinInstall, old: &[u8], new: &[u8], ctx: &str) {
    let live = fs::read(inst.live()).unwrap_or_else(|e| panic!("{ctx}: live binary missing: {e}"));
    assert!(
        live == old || live == new,
        "{ctx}: live binary is neither the old nor the new version (torn?)"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(inst.live()).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "{ctx}: live binary lost its exec bit");
    }
    // The journal is always readable (old or new, never torn).
    let p = inst.state_dir.join("state.json");
    if p.exists() {
        serde_json::from_slice::<serde_json::Value>(&fs::read(&p).unwrap())
            .unwrap_or_else(|e| panic!("{ctx}: torn journal: {e}"));
    }
}

fn record_points(healthy_new: bool) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    let rel = Release::new(&tmp.path().join("release"));
    let inst = BinInstall::new(tmp.path(), "1.0.0");
    rel.publish("1.1.0", 1000, healthy_new);
    let fp = FailPoints::recording();
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            fp.clone(),
        )
        .unwrap();
    up.apply().unwrap();
    fp.seen()
}

/// Runs `recover` to completion, crashing it too at `crash_recover_at` first
/// (if given) and checking bootability after that second crash.
fn recover_fully(
    mk: &dyn Fn(FailPoints) -> Updater,
    check: &dyn Fn(&str),
    crash_recover_at: Option<usize>,
    ctx: &str,
) -> bool {
    let mut second_crash = false;
    if let Some(j) = crash_recover_at {
        let mut up = mk(FailPoints::crash_at(j));
        match up.recover() {
            Err(Error::Crash(p)) => {
                second_crash = true;
                drop(up);
                check(&format!(
                    "{ctx}, then crashed again in recovery at #{j} ({p})"
                ));
            }
            Ok(_) => {}
            Err(e) => panic!("{ctx}: recovery failed: {e}"),
        }
    }
    let mut up = mk(FailPoints::none());
    up.recover()
        .unwrap_or_else(|e| panic!("{ctx}: recovery failed: {e}"));
    assert!(
        up.status().unwrap().state.pending.is_none(),
        "{ctx}: recovery left a pending update"
    );
    second_crash
}

fn crash_everywhere_binary(healthy_new: bool) {
    let points = record_points(healthy_new);
    assert!(
        points.len() >= 12,
        "expected many crash points, got {points:?}"
    );
    eprintln!(
        "binary driver, healthy_new={healthy_new}: {} crash points, each crashed again at every point of its recovery",
        points.len()
    );
    let old = binary_bytes("1.0.0", true);
    let new = binary_bytes("1.1.0", healthy_new);

    for (i, point) in points.iter().enumerate() {
        // Second-level crash index: None, then 0.. until recovery no longer crashes.
        let mut j: Option<usize> = None;
        loop {
            let tmp = tempfile::tempdir().unwrap();
            let rel = Release::new(&tmp.path().join("release"));
            let inst = BinInstall::new(tmp.path(), "1.0.0");
            rel.publish("1.1.0", 1000, healthy_new);
            let ctx = format!("crash at #{i} ({point}), healthy_new={healthy_new}");

            let mut up = inst
                .updater(
                    &rel.manifest_path(),
                    rel.signer.public(),
                    "1.0.0",
                    FailPoints::crash_at(i),
                )
                .unwrap();
            match up.apply() {
                Err(Error::Crash(p)) => assert_eq!(&p, point),
                other => panic!("{ctx}: expected the injected crash, got {other:?}"),
            }
            drop(up); // the process is gone; nothing else ran

            assert_bin_bootable(&inst, &old, &new, &ctx);

            let mk = |fp: FailPoints| {
                inst.updater(&rel.manifest_path(), rel.signer.public(), "1.0.0", fp)
                    .unwrap()
            };
            let check = |c: &str| assert_bin_bootable(&inst, &old, &new, c);
            let crashed_again = recover_fully(&mk, &check, j, &ctx);
            assert_bin_bootable(&inst, &old, &new, &format!("{ctx} after recovery"));

            // After recovery the journal and the disk agree …
            let mut up = mk(FailPoints::none());
            let st = up.status().unwrap().state;
            let live = fs::read(inst.live()).unwrap();
            let cur = st.current.as_ref().unwrap().version.clone();
            assert_eq!(
                live == new,
                cur == "1.1.0",
                "{ctx}: journal says {cur} but disk disagrees"
            );
            if !healthy_new {
                assert!(
                    live == old,
                    "{ctx}: an unhealthy version must never stay live after recovery"
                );
            }

            // … and the next scheduled run converges.
            let out = up
                .apply()
                .unwrap_or_else(|e| panic!("{ctx}: apply after recovery failed: {e}"));
            let live = fs::read(inst.live()).unwrap();
            if healthy_new {
                assert!(
                    matches!(out, Outcome::Updated { .. } | Outcome::UpToDate { .. }),
                    "{ctx}: {out:?}"
                );
                assert!(live == new, "{ctx}: good version did not end up installed");
            } else {
                assert!(
                    matches!(
                        out,
                        Outcome::WentBack { .. } | Outcome::SkippedVersion { .. }
                    ),
                    "{ctx}: {out:?}"
                );
                assert!(live == old, "{ctx}: bad version stayed live");
                assert!(
                    up.status().unwrap().state.is_skipped("1.1.0"),
                    "{ctx}: bad version not marked skipped"
                );
            }

            match j {
                None => j = Some(0),
                Some(n) if crashed_again => j = Some(n + 1),
                Some(_) => break,
            }
        }
    }
}

#[test]
fn kill_between_any_two_steps_of_a_good_update_leaves_a_bootable_install() {
    crash_everywhere_binary(true);
}

#[test]
fn kill_between_any_two_steps_of_a_failing_update_still_goes_back() {
    crash_everywhere_binary(false);
}

#[test]
fn crash_points_cover_every_phase() {
    let pts = record_points(false).join("\n");
    for needle in [
        "download:begin",
        "download:verified",
        "state[staging]:tmp-written",
        "binary:stage:tmp-written",
        "state[switching]:renamed",
        "binary:backup:tmp-written",
        "binary:before-switch",
        "binary:switched",
        "state[verifying]:renamed",
        "state[rolling-back]:renamed",
        "binary:restore:tmp-written",
        "binary:restore:renamed",
        "rolled-back",
        "state[went-back]:tmp-written",
    ] {
        assert!(pts.contains(needle), "no crash point {needle} in:\n{pts}");
    }
}

// ── the same, for the container-bundle driver ───────────────────────────────

fn assert_compose_bootable(inst: &ComposeInstall, old: &[u8], new: &[u8], ctx: &str) {
    let live = fs::read(inst.dir.join("docker-compose.yml"))
        .unwrap_or_else(|e| panic!("{ctx}: compose file missing: {e}"));
    assert!(
        live == old || live == new,
        "{ctx}: live compose file is torn"
    );
    // Whatever is running was started from a complete file. Nothing may be
    // running at this instant: the data is copied with the server stopped.
    if let Some(running) = inst.docker.running() {
        assert!(
            running.as_bytes() == old || running.as_bytes() == new,
            "{ctx}: stack running from a torn file"
        );
    }
}

fn crash_everywhere_compose(healthy_new: bool) {
    let points = {
        let tmp = tempfile::tempdir().unwrap();
        let rel = Release::new(&tmp.path().join("release"));
        let inst = ComposeInstall::new(tmp.path(), "1.0.0");
        rel.publish("1.1.0", 1000, healthy_new);
        let fp = FailPoints::recording();
        let mut up = inst
            .updater(
                &rel.manifest_path(),
                rel.signer.public(),
                "1.0.0",
                fp.clone(),
            )
            .unwrap();
        up.apply().unwrap();
        fp.seen()
    };
    assert!(
        points.iter().any(|p| p == "compose:pulled")
            && points.iter().any(|p| p == "compose:switched")
    );
    eprintln!(
        "compose driver, healthy_new={healthy_new}: {} crash points, each crashed again at every point of its recovery",
        points.len()
    );
    let old = compose_bytes("1.0.0", true);
    let new = compose_bytes("1.1.0", healthy_new);

    for (i, point) in points.iter().enumerate() {
        let mut j: Option<usize> = None;
        loop {
            let tmp = tempfile::tempdir().unwrap();
            let rel = Release::new(&tmp.path().join("release"));
            let inst = ComposeInstall::new(tmp.path(), "1.0.0");
            rel.publish("1.1.0", 1000, healthy_new);
            let ctx = format!("compose crash at #{i} ({point}), healthy_new={healthy_new}");

            let mut up = inst
                .updater(
                    &rel.manifest_path(),
                    rel.signer.public(),
                    "1.0.0",
                    FailPoints::crash_at(i),
                )
                .unwrap();
            assert!(matches!(up.apply(), Err(Error::Crash(_))), "{ctx}");
            drop(up);
            assert_compose_bootable(&inst, &old, &new, &ctx);

            let mk = |fp: FailPoints| {
                inst.updater(&rel.manifest_path(), rel.signer.public(), "1.0.0", fp)
                    .unwrap()
            };
            let check = |c: &str| assert_compose_bootable(&inst, &old, &new, c);
            let crashed_again = recover_fully(&mk, &check, j, &ctx);
            // Recovery alone, with no new update to help, has it running, on
            // the data that belongs to the version that runs.
            let in_step = |when: &str| {
                let running = inst
                    .docker
                    .running()
                    .unwrap_or_else(|| panic!("{ctx}: nothing runs {when}"));
                assert_eq!(
                    inst.docker.data.lock().unwrap().live,
                    schema_of(&running),
                    "{ctx}: {when}, the server and its databases do not match"
                );
            };
            in_step("after recovery");

            let mut up = mk(FailPoints::none());
            let out = up
                .apply()
                .unwrap_or_else(|e| panic!("{ctx}: apply after recovery failed: {e}"));
            in_step("after the next run");
            let live = fs::read(inst.dir.join("docker-compose.yml")).unwrap();
            let running = inst.docker.running().unwrap();
            assert_eq!(
                running.as_bytes(),
                &live[..],
                "{ctx}: the running stack is not the live compose file"
            );
            if healthy_new {
                assert!(
                    matches!(out, Outcome::Updated { .. } | Outcome::UpToDate { .. }),
                    "{ctx}: {out:?}"
                );
                assert!(live == new, "{ctx}");
            } else {
                assert!(
                    matches!(
                        out,
                        Outcome::WentBack { .. } | Outcome::SkippedVersion { .. }
                    ),
                    "{ctx}: {out:?}"
                );
                assert!(live == old, "{ctx}");
            }

            match j {
                None => j = Some(0),
                Some(n) if crashed_again => j = Some(n + 1),
                Some(_) => break,
            }
        }
    }
}

#[test]
fn compose_kill_between_any_two_steps_of_a_good_update() {
    crash_everywhere_compose(true);
}

#[test]
fn compose_kill_between_any_two_steps_of_a_failing_update() {
    crash_everywhere_compose(false);
}
