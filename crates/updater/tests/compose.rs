//! The container-bundle driver, against a fake `docker compose`.

mod common;

use std::fs;

use common::*;
use emerald_updater::driver::compose::unpinned_images;
use emerald_updater::{Error, FailPoints, Outcome};

fn setup() -> (tempfile::TempDir, Release, ComposeInstall) {
    let tmp = tempfile::tempdir().unwrap();
    let rel = Release::new(&tmp.path().join("release"));
    let inst = ComposeInstall::new(tmp.path(), "1.0.0");
    (tmp, rel, inst)
}

#[test]
fn good_update_pulls_before_switching_then_ups() {
    let (_t, rel, inst) = setup();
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

    let calls = inst.docker.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(
        calls[0].starts_with("docker compose -f ")
            && calls[0].ends_with(".docker-compose.yml.staged pull"),
        "{calls:?}"
    );
    assert_eq!(calls[1], "docker compose up -d --remove-orphans");
    assert_eq!(inst.live_text().as_bytes(), compose_bytes("1.1.0", true));
    assert_eq!(
        fs::read(inst.dir.join("docker-compose.yml.previous")).unwrap(),
        compose_bytes("1.0.0", true)
    );
    assert!(!inst.dir.join(".docker-compose.yml.staged").exists());
}

#[test]
fn compose_file_with_a_tag_instead_of_a_digest_is_refused() {
    let (_t, rel, inst) = setup();
    let floating =
        b"services:\n  backend:\n    image: registry.invalid/emerald-backend:latest\n".to_vec();
    rel.publish_with(
        "1.1.0",
        1000,
        &binary_bytes("1.1.0", true),
        &floating,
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
    let err = up.apply().unwrap_err();
    assert!(
        matches!(err, Error::BadManifest(ref m) if m.contains(":latest")),
        "{err}"
    );
    assert!(
        inst.docker.calls().is_empty(),
        "nothing may be pulled or started from an unpinned file"
    );
    assert_eq!(inst.live_text().as_bytes(), compose_bytes("1.0.0", true));
    assert!(up.status().unwrap().state.pending.is_none());
}

#[test]
fn unpinned_image_detection() {
    let d = "a".repeat(64);
    assert!(
        unpinned_images(&format!(
            "  image: x/y@sha256:{d}\n  image: \"x/z:v1@sha256:{d}\" # note\n"
        ))
        .is_empty()
    );
    assert_eq!(
        unpinned_images("image: x/y:latest\nimage: x/y\nimage: x/y@sha256:abc\n").len(),
        3
    );
}

#[test]
fn image_that_cannot_be_pulled_fails_before_anything_switches() {
    let (_t, rel, inst) = setup();
    rel.publish("1.1.0", 1000, true);
    inst.docker.fail_on("pull");
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    assert!(matches!(up.apply(), Err(Error::Driver(_))));
    assert_eq!(
        inst.live_text().as_bytes(),
        compose_bytes("1.0.0", true),
        "live file untouched"
    );
    assert!(
        !inst.docker.calls().iter().any(|c| c.contains(" up ")),
        "stack was never restarted"
    );
    let st = up.status().unwrap().state;
    assert!(st.pending.is_none());
    assert!(
        !st.is_skipped("1.1.0"),
        "a registry outage is not the version's fault"
    );

    // Registry back: the same version installs.
    inst.docker.clear_failures();
    assert!(matches!(up.apply().unwrap(), Outcome::Updated { .. }));
}

#[test]
fn failing_up_goes_back_to_the_previous_compose_file() {
    let (_t, rel, inst) = setup();
    rel.publish("1.1.0", 1000, true);
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    // `up` fails for the new file only: fail the first `up`, then recover.
    inst.docker.fail_on("up");
    let err = up.apply();
    // Go-back needs `up` too; with `up` still failing the restore is retried
    // by the next run rather than reported as done.
    assert!(err.is_err());
    assert_eq!(
        up.status().unwrap().state.pending.as_ref().unwrap().phase,
        emerald_updater::Phase::RollingBack
    );
    inst.docker.clear_failures();
    let out = up.apply().unwrap();
    assert!(matches!(out, Outcome::WentBack { .. }), "{out:?}");
    assert_eq!(inst.live_text().as_bytes(), compose_bytes("1.0.0", true));
    assert_eq!(
        inst.docker.running().unwrap().as_bytes(),
        compose_bytes("1.0.0", true)
    );
    assert!(up.status().unwrap().state.is_skipped("1.1.0"));
}

#[test]
fn unhealthy_stack_goes_back_and_reapplies_previous() {
    let (_t, rel, inst) = setup();
    rel.publish("1.1.0", 1000, false);
    let mut up = inst
        .updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap();
    let out = up.apply().unwrap();
    assert!(matches!(out, Outcome::WentBack { .. }), "{out:?}");
    let calls = inst.docker.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.ends_with("up -d --remove-orphans"))
            .count(),
        2,
        "{calls:?}"
    );
    assert_eq!(inst.live_text().as_bytes(), compose_bytes("1.0.0", true));
    assert_eq!(
        inst.docker.running().unwrap().as_bytes(),
        compose_bytes("1.0.0", true)
    );
    assert!(matches!(
        up.apply().unwrap(),
        Outcome::SkippedVersion { .. }
    ));
}

#[test]
fn operator_rollback_reapplies_previous_file() {
    let (_t, rel, inst) = setup();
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
    assert!(matches!(up.rollback().unwrap(), Outcome::WentBack { .. }));
    assert_eq!(
        inst.docker.running().unwrap().as_bytes(),
        compose_bytes("1.0.0", true)
    );
}

#[test]
fn the_one_container_install_updates_and_goes_back_on_its_own_file() {
    let tmp = tempfile::tempdir().unwrap();
    let rel = Release::new(&tmp.path().join("release"));
    let inst = ComposeInstall::one(tmp.path(), "1.0.0");
    let one = |v, healthy| one_container(&compose_bytes(v, healthy));
    let updater = |current| {
        inst.updater(
            &rel.manifest_path(),
            rel.signer.public(),
            current,
            FailPoints::none(),
        )
        .unwrap()
    };

    rel.publish("1.1.0", 1000, true);
    assert!(matches!(
        updater("1.0.0").apply().unwrap(),
        Outcome::Updated { .. }
    ));
    assert_eq!(inst.live_text().as_bytes(), one("1.1.0", true));
    assert_eq!(
        inst.docker.calls()[1],
        "docker compose -f docker-compose.one.yml up -d --remove-orphans"
    );

    // An unhealthy release goes back to the same file's previous version.
    rel.publish("1.2.0", 2000, false);
    let _ = updater("1.1.0").apply();
    assert_eq!(inst.live_text().as_bytes(), one("1.1.0", true));
    assert_eq!(
        inst.docker.running().unwrap().as_bytes(),
        one("1.1.0", true)
    );
    // The five-container file never appeared beside it: that would be a
    // second, empty server at the next plain `docker compose up`.
    assert!(!inst.dir.join("docker-compose.yml").exists());
}

#[test]
fn a_folder_with_both_bundles_is_never_guessed_at() {
    use emerald_updater::driver::compose::ComposeDriver;
    let tmp = tempfile::tempdir().unwrap();
    assert!(ComposeDriver::detect(tmp.path()).is_err(), "neither");
    let inst = ComposeInstall::one(tmp.path(), "1.0.0");
    fs::write(
        inst.dir.join("docker-compose.yml"),
        compose_bytes("1.0.0", true),
    )
    .unwrap();
    let err = ComposeDriver::detect(&inst.dir).err().unwrap();
    assert!(err.to_string().contains("driver.file"), "{err}");
}
