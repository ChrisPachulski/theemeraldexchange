use super::*;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn session_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("index.m3u8"), "#EXTM3U\n").unwrap();
    std::fs::write(dir.join("seg_00000.ts"), vec![0x47; 4096]).unwrap();
    dir
}

/// Simulator seed 42: iptv was SIGKILLed with viewers tuned. Their session
/// dirs stayed in the temp dir for good, and outside a container so did the
/// ffmpeg of each, still cutting segments into its dir.
#[test]
#[cfg_attr(not(target_os = "linux"), ignore = "orphans are found through /proc")]
fn the_boot_sweep_removes_a_dead_process_session_dirs_and_their_writers_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let quiet = session_dir(root, "remux_101_local_viewer_1797983520731");
    let busy = session_dir(root, "remux_102_plex_test_1797983530399");
    // The orphaned ffmpeg: runs in its session dir and keeps adding files,
    // which is what makes a plain remove_dir_all fail "Directory not empty".
    let mut writer = Command::new("/bin/sh")
        .args([
            "-c",
            "i=0; while :; do i=$((i+1)); echo x > seg_$i.ts; done",
        ])
        .current_dir(&busy)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    // Not ours to touch: other names, a file and a symlink named like a session.
    let other = root.join("uploads");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("keep.txt"), "keep").unwrap();
    let near = root.join("remux_notes");
    std::fs::create_dir_all(&near).unwrap();
    std::fs::write(near.join("keep.txt"), "keep").unwrap();
    let file = root.join("remux_7_a_123");
    std::fs::write(&file, "keep").unwrap();
    let link = root.join("remux_8_a_456");
    std::os::unix::fs::symlink(&other, &link).unwrap();
    // A process that merely sits in the temp dir itself (a feed-check capture).
    let mut bystander = Command::new("sleep")
        .arg("30")
        .current_dir(root)
        .spawn()
        .unwrap();
    let wrote = busy.join("seg_3.ts");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !wrote.exists() {
        assert!(Instant::now() < deadline, "the writer never wrote");
        std::thread::sleep(Duration::from_millis(10));
    }

    let swept = sweep(root);

    let left: Vec<_> = [&quiet, &busy].into_iter().filter(|d| d.exists()).collect();
    let writer_alive = writer.try_wait().unwrap().is_none();
    let bystander_alive = bystander.try_wait().unwrap().is_none();
    let _ = (writer.kill(), bystander.kill());
    let status = writer.wait().unwrap();
    let _ = bystander.wait();
    assert!(left.is_empty(), "dead session dirs left behind: {left:?}");
    assert!(!writer_alive, "the orphaned writer is still running");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(
        bystander_alive,
        "a process outside a session dir was killed"
    );
    assert_eq!(
        swept,
        Swept {
            removed: 2,
            killed: 1,
            left: Vec::new()
        }
    );
    assert_eq!(
        std::fs::read_to_string(other.join("keep.txt")).unwrap(),
        "keep"
    );
    assert_eq!(
        std::fs::read_to_string(near.join("keep.txt")).unwrap(),
        "keep"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
}

#[test]
fn a_missing_or_clean_temp_dir_is_nothing_to_sweep() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(sweep(&tmp.path().join("never-created")), Swept::default());
    assert_eq!(sweep(tmp.path()), Swept::default());
}

#[tokio::test]
async fn a_started_session_runs_in_a_dir_the_sweep_would_recognise() {
    let fake = crate::remux::tests::Fake::new("exec sleep 30\n");
    let r = crate::remux::tests::remux_with(fake, &[], crate::remux::Timings::default());
    let s = r
        .remux
        .start("11", "plex:a/b test", "https://x/y.ts", false)
        .unwrap()
        .unwrap();
    assert_eq!(session_dirs(s.dir.parent().unwrap()), vec![s.dir.clone()]);
    r.remux.stop(&s.session_id, "test");
}

/// A tuner session's dir ends in `<ms>-<n>` and a waiting encoder's is
/// `spare_<n>`: the sweep took neither for a session and left both behind.
#[test]
fn every_dir_the_remux_makes_is_one_the_sweep_recognises() {
    for name in [
        session_dir_name("remux:11:plex_a:1766000000000"),
        session_dir_name("remux:10A1B2C3/5.1:plex_a:1766000000000-7"),
        spare_dir_name(0),
        spare_dir_name(42),
    ] {
        assert!(is_session_dir_name(&name), "{name}");
    }
    for name in [
        "remux_",
        "remux_11_plex_a_",
        "remux_11_plex_a_17-",
        "remux_11_plex_a_-7",
        "remux_11_plex_a_17-x",
        "spare_",
        "spare_x",
        "spares_1",
        "feedcheck_1",
    ] {
        assert!(!is_session_dir_name(name), "{name}");
    }
}

#[test]
fn the_sweep_removes_tuner_session_and_waiting_encoder_dirs_and_nothing_else() {
    let tmp = tempfile::tempdir().unwrap();
    session_dir(
        tmp.path(),
        &session_dir_name("remux:5.1:plex_a:1766000000000-7"),
    );
    session_dir(tmp.path(), &spare_dir_name(3));
    let other = session_dir(tmp.path(), "feedcheck_1");
    let swept = sweep(tmp.path());
    assert_eq!((swept.removed, swept.left), (2, Vec::new()));
    assert!(other.exists());
}
