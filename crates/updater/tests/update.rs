//! End-to-end behaviour of the engine with the single-binary driver, against
//! a local release fixture (files, and a loopback HTTP server).

mod common;

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::*;
use emerald_updater::{Check, Error, FailPoints, Outcome};

fn setup(current: &str) -> (tempfile::TempDir, Release, BinInstall) {
    let tmp = tempfile::tempdir().unwrap();
    let rel = Release::new(&tmp.path().join("release"));
    let inst = BinInstall::new(tmp.path(), current);
    (tmp, rel, inst)
}

#[test]
fn good_update_switches_and_keeps_previous() {
    let (_t, rel, inst) = setup("1.0.0");
    rel.publish("1.1.0", 1000, true);
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();

    assert!(
        matches!(up.check().unwrap(), Check::Available { ref version, .. } if version == "1.1.0")
    );
    assert_eq!(
        inst.live_text(),
        String::from_utf8(binary_bytes("1.0.0", true)).unwrap(),
        "check must not change the install"
    );

    let out = up.apply().unwrap();
    assert_eq!(
        out,
        Outcome::Updated {
            from: Some("1.0.0".into()),
            to: "1.1.0".into()
        }
    );
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.1.0", true));
    assert_eq!(
        fs::read(inst.dir.join("emerald.previous")).unwrap(),
        binary_bytes("1.0.0", true)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(inst.live()).unwrap().permissions().mode() & 0o111,
            0o111
        );
    }
    let st = up.status().unwrap().state;
    assert_eq!(st.current.unwrap().version, "1.1.0");
    assert_eq!(st.previous.unwrap().version, "1.0.0");
    assert!(st.pending.is_none());

    // Idempotent: nothing more to do.
    assert!(matches!(up.apply().unwrap(), Outcome::UpToDate { .. }));
}

#[test]
fn good_update_over_http() {
    let (_t, rel, inst) = setup("1.0.0");
    rel.publish("1.1.0", 1000, true);
    let base = serve_dir(rel.dir.clone());
    let url = format!("{base}/release-manifest.json");
    let mut up = inst
        .updater(&url, rel.signer.public(), "1.0.0", FailPoints::none())
        .unwrap();
    assert!(matches!(up.apply().unwrap(), Outcome::Updated { .. }));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.1.0", true));
}

#[test]
fn missing_manifest_over_http_is_an_error_not_an_update() {
    let (_t, rel, inst) = setup("1.0.0");
    let base = serve_dir(rel.dir.clone());
    let mut up = inst
        .updater(
            &format!("{base}/release-manifest.json"),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    assert!(matches!(up.apply(), Err(Error::Fetch(_))));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.0.0", true));
}

#[test]
fn bad_signature_is_refused() {
    let (_t, rel, inst) = setup("1.0.0");
    // Signed by a key the install does not trust.
    let stranger = Signer::new();
    rel.publish_with(
        "1.1.0",
        1000,
        &binary_bytes("1.1.0", true),
        &compose_bytes("1.1.0", true),
        &stranger,
    );
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    assert!(matches!(up.apply(), Err(Error::BadSignature)));

    // Correctly signed, then one byte of the manifest changed.
    rel.publish("1.1.0", 1000, true);
    let p = rel.dir.join("release-manifest.json");
    let text = fs::read_to_string(&p).unwrap().replace("1.1.0", "1.1.1");
    fs::write(&p, text).unwrap();
    assert!(matches!(up.apply(), Err(Error::BadSignature)));

    // Garbage and missing signatures.
    rel.publish("1.1.0", 1000, true);
    fs::write(rel.dir.join("release-manifest.json.sig"), "not base64 !!").unwrap();
    assert!(matches!(up.apply(), Err(Error::BadSignature)));
    fs::remove_file(rel.dir.join("release-manifest.json.sig")).unwrap();
    assert!(matches!(up.apply(), Err(Error::Fetch(_))));

    assert_eq!(
        inst.live_text().as_bytes(),
        binary_bytes("1.0.0", true),
        "install untouched"
    );
    let st = up.status().unwrap().state;
    assert!(
        st.pending.is_none() && st.floor.is_none(),
        "an unverified manifest must not move the floor"
    );
}

#[test]
fn tampered_artifact_is_refused() {
    let (_t, rel, inst) = setup("1.0.0");
    rel.publish("1.1.0", 1000, true);
    let art = rel.dir.join(format!("emerald-{TARGET}"));
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();

    // Same length, different bytes.
    let mut evil = binary_bytes("1.1.0", true);
    let n = evil.len();
    evil[n - 2] ^= 0x01;
    fs::write(&art, &evil).unwrap();
    assert!(matches!(up.apply(), Err(Error::Tampered(_))));

    // Longer than declared (must not be read without bound).
    let mut long = binary_bytes("1.1.0", true);
    long.extend_from_slice(&[b'x'; 4096]);
    fs::write(&art, &long).unwrap();
    assert!(matches!(up.apply(), Err(Error::Tampered(_))));

    // Truncated.
    fs::write(&art, &binary_bytes("1.1.0", true)[..10]).unwrap();
    assert!(matches!(up.apply(), Err(Error::Tampered(_))));

    assert_eq!(
        inst.live_text().as_bytes(),
        binary_bytes("1.0.0", true),
        "install untouched"
    );
    assert!(
        !inst.dir.join(".emerald.staged").exists(),
        "nothing staged from a tampered download"
    );
    assert!(up.status().unwrap().state.pending.is_none());

    // The honest artifact still installs afterwards (tampering is not a skip).
    fs::write(&art, binary_bytes("1.1.0", true)).unwrap();
    assert!(matches!(up.apply().unwrap(), Outcome::Updated { .. }));
}

#[test]
fn unhealthy_version_goes_back_and_is_skipped() {
    let (_t, rel, inst) = setup("1.0.0");
    rel.publish("1.1.0", 1000, false); // never answers health
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();

    let out = up.apply().unwrap();
    assert!(
        matches!(out, Outcome::WentBack { ref version, .. } if version == "1.1.0"),
        "{out:?}"
    );
    assert_eq!(
        inst.live_text().as_bytes(),
        binary_bytes("1.0.0", true),
        "previous version is live again"
    );
    let st = up.status().unwrap().state;
    assert_eq!(st.current.as_ref().unwrap().version, "1.0.0");
    assert!(st.pending.is_none());
    assert!(st.is_skipped("1.1.0"));

    // The bad version is never retried …
    assert!(
        matches!(up.apply().unwrap(), Outcome::SkippedVersion { ref version, .. } if version == "1.1.0")
    );
    assert!(matches!(up.check().unwrap(), Check::Skipped { .. }));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.0.0", true));

    // … but the fixed release after it is.
    rel.publish("1.1.1", 1100, true);
    assert_eq!(
        up.apply().unwrap(),
        Outcome::Updated {
            from: Some("1.0.0".into()),
            to: "1.1.1".into()
        }
    );
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.1.1", true));
}

#[test]
fn healthy_but_wrong_version_serving_is_not_healthy() {
    // The artifact claims 1.1.0 in the manifest but the program that comes up
    // reports 1.0.9: "healthy but serving another build" must go back.
    let (_t, rel, inst) = setup("1.0.0");
    rel.publish_with(
        "1.1.0",
        1000,
        &binary_bytes("1.0.9", true),
        &compose_bytes("1.1.0", true),
        &rel.signer,
    );
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    assert!(matches!(up.apply().unwrap(), Outcome::WentBack { .. }));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.0.0", true));
}

#[test]
fn downgrade_is_refused() {
    let (_t, rel, inst) = setup("1.2.0");
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.2.0",
            FailPoints::none(),
        )
        .unwrap();

    // 1. Older than what is installed — correctly signed, still refused.
    rel.publish("1.1.0", 900, true);
    assert!(matches!(up.apply(), Err(Error::Downgrade(_))));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.2.0", true));

    // 2. Replay below the floor: 1.4.0 was SEEN (not installed: its artifact
    //    is unavailable), then a genuine signed 1.3.0 manifest is served.
    //    1.3.0 > installed 1.2.0, but it is older than the newest seen.
    rel.publish("1.4.0", 2000, true);
    assert!(matches!(up.check().unwrap(), Check::Available { .. }));
    rel.publish("1.3.0", 1500, true);
    assert!(matches!(up.apply(), Err(Error::Downgrade(_))));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.2.0", true));

    // 3. Higher version number, but dated before the newest seen manifest.
    rel.publish("1.5.0", 1999, true);
    assert!(matches!(up.apply(), Err(Error::Downgrade(_))));

    // 4. The floor survives a restart of the updater.
    drop(up);
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.2.0",
            FailPoints::none(),
        )
        .unwrap();
    rel.publish("1.3.0", 1500, true);
    assert!(matches!(up.apply(), Err(Error::Downgrade(_))));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.2.0", true));

    // 5. A genuinely newer release is accepted.
    rel.publish("1.5.0", 3000, true);
    assert!(matches!(up.apply().unwrap(), Outcome::Updated { ref to, .. } if to == "1.5.0"));

    // 6. And after it, the just-replaced version cannot be pushed back in.
    rel.publish("1.4.0", 2000, true);
    assert!(matches!(up.apply(), Err(Error::Downgrade(_))));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.5.0", true));
}

#[test]
fn same_version_is_up_to_date_and_prerelease_orders_below_release() {
    let (_t, rel, inst) = setup("1.2.0");
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "v1.2.0",
            FailPoints::none(),
        )
        .unwrap();
    rel.publish("v1.2.0", 1000, true);
    assert!(matches!(up.apply().unwrap(), Outcome::UpToDate { .. }));
    rel.publish("1.2.0-rc.1", 1001, true);
    assert!(matches!(up.apply(), Err(Error::Downgrade(_))));
}

#[test]
fn wrong_product_and_unknown_schema_are_refused() {
    let (_t, rel, inst) = setup("1.0.0");
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    for (k, v) in [
        ("product", serde_json::json!("other")),
        ("schema", serde_json::json!(2)),
    ] {
        let mut m = serde_json::json!({"schema": 1, "product": "emerald", "version": "1.1.0", "released_at": 1, "expires_at": 9999999999u64, "artifacts": []});
        m[k] = v;
        let bytes = serde_json::to_vec(&m).unwrap();
        fs::write(rel.dir.join("release-manifest.json"), &bytes).unwrap();
        fs::write(
            rel.dir.join("release-manifest.json.sig"),
            rel.signer.sign(&bytes),
        )
        .unwrap();
        assert!(matches!(up.apply(), Err(Error::BadManifest(_))), "{k}");
    }
}

#[test]
fn operator_rollback_restores_previous_and_skips_current() {
    let (_t, rel, inst) = setup("1.0.0");
    rel.publish("1.1.0", 1000, true);
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    assert!(matches!(up.apply().unwrap(), Outcome::Updated { .. }));

    let out = up.rollback().unwrap();
    assert!(matches!(out, Outcome::WentBack { ref version, .. } if version == "1.1.0"));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.0.0", true));
    let st = up.status().unwrap().state;
    assert_eq!(st.current.unwrap().version, "1.0.0");
    assert!(st.previous.is_none());
    // The schedule must not put 1.1.0 straight back.
    assert!(matches!(
        up.apply().unwrap(),
        Outcome::SkippedVersion { .. }
    ));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.0.0", true));
    // Nothing further to go back to.
    assert!(up.rollback().is_err());
}

#[test]
fn rollback_refuses_a_previous_file_that_is_not_the_recorded_version() {
    let (_t, rel, inst) = setup("1.0.0");
    rel.publish("1.1.0", 1000, true);
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    up.apply().unwrap();
    fs::write(inst.dir.join("emerald.previous"), b"something else").unwrap();
    assert!(matches!(up.rollback(), Err(Error::Driver(_))));
    assert_eq!(
        inst.live_text().as_bytes(),
        binary_bytes("1.1.0", true),
        "a bad go-back target must not replace a working install"
    );
}

#[test]
fn second_updater_on_the_same_install_is_locked_out() {
    let (_t, rel, inst) = setup("1.0.0");
    let _a = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    assert!(matches!(
        inst.updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none()
        ),
        Err(Error::Locked)
    ));
}

#[test]
fn corrupt_journal_is_an_error_not_a_reset() {
    let (_t, rel, inst) = setup("1.0.0");
    rel.publish("1.1.0", 1000, true);
    fs::create_dir_all(&inst.state_dir).unwrap();
    fs::write(inst.state_dir.join("state.json"), b"{ not json").unwrap();
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    assert!(matches!(up.apply(), Err(Error::State(_))));
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.0.0", true));
}

#[test]
fn scheduled_loop_picks_up_a_release_published_later_and_survives_errors() {
    let (_t, rel, inst) = setup("1.0.0");
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    let stop = AtomicBool::new(false);
    let mut seen = Vec::new();
    let mut ticks = 0;
    // Tick 0: no manifest at all (error). Tick 1: release appears.
    up.run_scheduled(Duration::from_millis(10), &stop, |r| {
        ticks += 1;
        seen.push(match r {
            Ok(o) => format!("{o:?}"),
            Err(e) => format!("ERR {e}"),
        });
        if ticks == 1 {
            rel.publish("1.1.0", 1000, true);
        }
        if ticks == 3 {
            stop.store(true, Ordering::SeqCst);
        }
    });
    assert!(seen[0].starts_with("ERR"), "{seen:?}");
    assert!(seen[1].contains("Updated"), "{seen:?}");
    assert!(seen[2].contains("UpToDate"), "{seen:?}");
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.1.0", true));
}

#[test]
fn a_wall_clock_that_jumped_cannot_stretch_the_health_wait() {
    // Journal says "verifying until ten hours from now" (as it would after
    // the clock was set back mid-update). The broken version must still be
    // sent back after the configured deadline, not after ten hours.
    let (_t, rel, inst) = setup("1.0.0");
    rel.publish("1.1.0", 1000, false);
    let points = {
        let fp = FailPoints::recording();
        let tmp = tempfile::tempdir().unwrap();
        let i2 = BinInstall::new(tmp.path(), "1.0.0");
        let mut up = i2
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
    let at = points.iter().position(|p| p == "health:begin").unwrap();
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::crash_at(at),
        )
        .unwrap();
    assert!(matches!(up.apply(), Err(Error::Crash(_))));
    drop(up);

    let journal = inst.state_dir.join("state.json");
    let mut st: serde_json::Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    let far = st["pending"]["deadline_unix_ms"].as_u64().unwrap() + 10 * 3600 * 1000;
    st["pending"]["deadline_unix_ms"] = far.into();
    fs::write(&journal, serde_json::to_vec(&st).unwrap()).unwrap();

    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    let t0 = std::time::Instant::now();
    let out = up.recover().unwrap();
    assert!(matches!(out, Some(Outcome::WentBack { .. })), "{out:?}");
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "waited {:?}",
        t0.elapsed()
    );
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.0.0", true));
}

/// Freeze attack: an old, correctly signed manifest served for good.
#[test]
fn an_expired_manifest_is_not_believed() {
    let (_t, rel, inst) = setup("1.0.0");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let updater = || {
        inst.updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap()
    };
    rel.expires_at.set(now - 5);
    rel.publish("1.1.0", now - 100, true);
    let e = updater().apply().unwrap_err();
    assert!(matches!(e, Error::Expired(_)), "{e}");
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.0.0", true));

    // Signed again, for longer: believed.
    rel.expires_at.set(now + 1000);
    rel.publish("1.1.0", now, true);
    assert!(matches!(
        updater().apply().unwrap(),
        Outcome::Updated { .. }
    ));
    let confirmed = updater().status().unwrap().state.confirmed_at;
    assert!(confirmed.is_some());

    // One that does not say is not one of ours.
    rel.expires_at.set(0);
    rel.publish("1.2.0", now + 6000, true);
    assert!(matches!(updater().apply(), Err(Error::BadManifest(_))));
}

#[test]
fn an_update_waits_for_its_moment_and_is_asked_about_twice() {
    use emerald_updater::Go;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    let (_t, rel, inst) = setup("1.0.0");
    rel.publish("1.1.0", 1000, true);
    let asked = Arc::new(AtomicUsize::new(0));
    // Quiet on the first question; by the second someone pressed play.
    let gate = |busy_from: usize, busy_to: usize| {
        let asked = asked.clone();
        move |_since: u64| {
            let n = asked.fetch_add(1, Ordering::SeqCst);
            if (busy_from..busy_to).contains(&n) {
                Go::Wait("someone is watching".into())
            } else {
                Go::Now
            }
        }
    };
    let mk = |from, to| {
        inst.updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap()
        .with_gate(Box::new(gate(from, to)))
    };
    let mut up = mk(1, 3);
    let out = up.apply().unwrap();
    assert!(
        matches!(out, Outcome::Waiting { ref reason, .. } if reason == "someone is watching"),
        "{out:?}"
    );
    assert_eq!(inst.live_text().as_bytes(), binary_bytes("1.0.0", true));
    let st = up.status().unwrap().state;
    let since = st.waiting.as_ref().unwrap().since;
    assert!(st.pending.is_none());

    // A newer release meanwhile does not restart the clock.
    rel.publish("1.1.1", 2000, true);
    assert!(matches!(up.apply().unwrap(), Outcome::Waiting { .. }));
    let w = up.status().unwrap().state.waiting.unwrap();
    assert_eq!((w.version.as_str(), w.since), ("1.1.1", since));

    assert_eq!(up.ask_again().unwrap(), Some(Go::Now));
    assert!(matches!(up.apply().unwrap(), Outcome::Updated { .. }));
    assert_eq!(up.ask_again().unwrap(), None);
}
