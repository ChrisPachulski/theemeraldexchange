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
    let all = "media-core transcoder iptv recommender backend";
    let copy = |svc: &str, dir: &str| {
        let id = &inst.docker.data.lock().unwrap().backup.clone().unwrap().0;
        format!(
            "docker compose -f docker-compose.yml run --rm --no-deps -T {svc} sh -c SCRIPT backup {dir} {id}"
        )
    };
    assert_eq!(
        calls,
        [
            format!("docker compose -f .docker-compose.yml.staged pull {all}"),
            format!("docker compose -f docker-compose.yml stop {all}"),
            copy("media-core", "/data"),
            copy("iptv", "/data"),
            copy("recommender", "/data"),
            copy("backend", "/app/data"),
            format!("docker compose -f docker-compose.yml up -d {all}"),
            "docker compose -f docker-compose.yml config --services".into(),
        ]
    );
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
fn going_back_puts_the_databases_back_and_keeping_does_not() {
    let (_t, rel, inst) = setup();
    inst.docker.data.lock().unwrap().live = 0;
    let updater = || {
        inst.updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap()
    };
    rel.publish("1.1.0", 1000, true);
    assert!(matches!(
        updater().apply().unwrap(),
        Outcome::Updated { .. }
    ));
    assert_eq!(inst.docker.data.lock().unwrap().live, 1, "migrated, kept");
    rel.publish("1.2.0", 2000, false);
    assert!(matches!(
        updater().apply().unwrap(),
        Outcome::WentBack { .. }
    ));
    assert_eq!(
        inst.docker.data.lock().unwrap().live,
        1,
        "1.2.0 migrated to 2; 1.1.0 must not meet that"
    );
}

#[test]
fn no_room_for_the_backup_leaves_the_server_running_and_the_version_welcome() {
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
    inst.docker.fail_on("run");
    assert!(matches!(up.apply(), Err(Error::Driver(_))));
    assert_eq!(
        inst.docker.running().unwrap().as_bytes(),
        compose_bytes("1.0.0", true),
        "started again on the version it had"
    );
    let st = up.status().unwrap().state;
    assert!(st.pending.is_none() && !st.is_skipped("1.1.0"));
    inst.docker.clear_failures();
    assert!(matches!(up.apply().unwrap(), Outcome::Updated { .. }));
}

#[test]
fn a_compose_file_edited_by_hand_is_not_overwritten() {
    let (_t, rel, inst) = setup();
    let updater = || {
        inst.updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap()
    };
    rel.publish("1.0.0", 1000, true);
    assert!(matches!(
        updater().apply().unwrap(),
        Outcome::UpToDate { .. }
    ));
    let live = inst.dir.join("docker-compose.yml");
    let edited = [compose_bytes("1.0.0", true), b"# mine\n".to_vec()].concat();
    fs::write(&live, &edited).unwrap();
    rel.publish("1.1.0", 2000, true);
    let e = updater().apply().unwrap_err();
    assert!(matches!(e, Error::Paused(_)), "{e}");
    assert_eq!(fs::read(&live).unwrap(), edited);

    // The installer, run again, put the newest release there: carry on.
    fs::write(&live, compose_bytes("1.1.0", true)).unwrap();
    assert!(matches!(
        updater().apply().unwrap(),
        Outcome::UpToDate { current: Some(v) } if v == "1.1.0"
    ));
    rel.publish("1.2.0", 3000, true);
    assert!(matches!(
        updater().apply().unwrap(),
        Outcome::Updated { .. }
    ));
}

#[test]
fn images_with_no_way_back_to_them_are_removed() {
    let (_t, rel, inst) = setup();
    for (v, t) in [("1.1.0", 1000), ("1.2.0", 2000)] {
        rel.publish(v, t, true);
        inst.updater(
            &rel.manifest_path(),
            rel.signer.public(),
            "1.0.0",
            FailPoints::none(),
        )
        .unwrap()
        .apply()
        .unwrap();
    }
    let removed: Vec<String> = inst
        .docker
        .calls()
        .into_iter()
        .filter(|c| c.contains("image rm"))
        .collect();
    let of = |v: &str| String::from_utf8(compose_bytes(v, true)).unwrap();
    assert_eq!(removed.len(), 2, "{removed:?}");
    for r in &removed {
        let image = r.strip_prefix("docker image rm ").unwrap();
        assert!(of("1.0.0").contains(image), "{image}");
    }
}

#[test]
fn the_servers_answer_is_worth_exactly_one_word() {
    use emerald_updater::driver::compose::{Activity, ComposeDriver};
    use std::time::Duration;
    let tmp = tempfile::tempdir().unwrap();
    let inst = ComposeInstall::one(tmp.path(), "1.0.0");
    let ask = |answer: &str| {
        inst.docker
            .answers
            .lock()
            .unwrap()
            .insert("600".into(), answer.into());
        ComposeDriver::detect(&inst.dir)
            .unwrap()
            .with_runner(inst.docker.clone())
            .activity(Duration::from_secs(600))
    };
    assert_eq!(ask("idle\n"), Activity::Unknown, "too old to be asked");
    assert!(inst.docker.calls().is_empty());
    let file = inst.dir.join(ONE_FILE);
    let text = fs::read_to_string(&file).unwrap() + "      - ./updates:/updates:ro\n";
    fs::write(file, text).unwrap();
    assert_eq!(ask("idle\n"), Activity::Idle);
    assert_eq!(ask("busy playback\n"), Activity::Playback);
    assert_eq!(ask("busy recording\n"), Activity::Recording);
    for odd in ["", "idle", "idle\nidle\n", "idle; rm -rf /\n", "busy\n"] {
        assert_eq!(ask(odd), Activity::Unknown, "{odd:?}");
    }
    assert_eq!(
        inst.docker.calls()[0],
        "docker compose -f docker-compose.one.yml exec -T emerald emerald --busy 600"
    );
}

#[test]
fn files_the_household_added_stay_part_of_the_install() {
    let (_t, rel, inst) = setup();
    fs::write(
        inst.dir.join(".env"),
        "COMPOSE_FILE=docker-compose.yml:gpu.yml\n",
    )
    .unwrap();
    rel.publish("1.1.0", 1000, true);
    inst.updater(
        &rel.manifest_path(),
        rel.signer.public(),
        "1.0.0",
        FailPoints::none(),
    )
    .unwrap()
    .apply()
    .unwrap();
    let calls = inst.docker.calls();
    assert!(
        calls[0].starts_with("docker compose -f .docker-compose.yml.staged -f gpu.yml pull"),
        "{calls:?}"
    );
    assert!(calls[1].starts_with("docker compose -f docker-compose.yml -f gpu.yml stop"));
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
        calls.iter().filter(|c| c.contains(" up -d ")).count(),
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
    assert!(
        inst.docker
            .calls()
            .contains(&"docker compose -f docker-compose.one.yml up -d emerald".into())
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

#[test]
fn the_shipped_bundles_carry_the_line_the_updater_looks_for() {
    // Without it the updater never asks "is anyone watching?" and every update
    // waits a week. The line is in selfhost/, its reader in driver/compose.rs.
    for file in ["docker-compose.one.yml", "docker-compose.yml"] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../selfhost")
            .join(file);
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.lines().any(|l| l.trim() == "- ./updates:/updates:ro"),
            "{file} lost its updates mount"
        );
    }
}
