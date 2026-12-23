//! The every-commit pass: all seeds and past failures, then a fixed-seed burst
//! per target. One test, so the heap counters see one target at a time.

use std::time::{Duration, Instant};

use emerald_fuzz::{corpus, guard, runner, targets};

#[global_allocator]
static ALLOC: guard::Counting = guard::Counting;

#[test]
fn every_target_survives_its_corpus_and_a_fixed_burst() {
    // A deeper local run: EEX_FUZZ_BURST_MS=10000 cargo test -p emerald-fuzz.
    let burst = std::env::var("EEX_FUZZ_BURST_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(900);
    let artifacts = std::env::temp_dir().join("eex-fuzz-artifacts");
    let mut failures = Vec::new();
    let started = Instant::now();
    for t in targets::ALL {
        let r = runner::run(
            t,
            &runner::Options {
                seed: 0x5eed,
                time: Duration::from_millis(burst),
                max_execs: 20_000,
                artifacts: artifacts.clone(),
            },
        );
        assert!(r.execs > 0, "{} ran nothing", t.name);
        for f in r.found {
            let path = artifacts.join(format!("{}-{}", t.name, corpus::hash_name(&f.input)));
            let _ = std::fs::create_dir_all(&artifacts);
            let _ = std::fs::write(&path, &f.input);
            failures.push(format!(
                "{}: {}\n  input {}: {:?}",
                t.name,
                f.failure,
                path.display(),
                String::from_utf8_lossy(&f.input[..f.input.len().min(400)])
            ));
        }
    }
    assert!(
        guard::allocator_installed(),
        "the memory bound was not checked"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    eprintln!("{} targets in {:?}", targets::ALL.len(), started.elapsed());
}

/// A regression folder no target reads would replay nothing, silently.
#[test]
fn every_corpus_folder_names_a_target() {
    for sub in ["corpus", "regressions"] {
        let Ok(rd) = std::fs::read_dir(corpus::fuzz_dir().join(sub)) else {
            continue;
        };
        for e in rd.flatten().filter(|e| e.path().is_dir()) {
            let name = e.file_name().to_string_lossy().into_owned();
            assert!(
                targets::find(&name).is_some(),
                "fuzz/{sub}/{name} has no target"
            );
        }
    }
}

/// The guard itself: a panic, a slow input and a blowup are each reported.
#[test]
fn the_guard_reports_each_kind_of_failure() {
    // In a child process: this binary's counters are shared by its threads.
    if std::env::var_os("EEX_FUZZ_GUARD_CHILD").is_none() {
        let ok = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "the_guard_reports_each_kind_of_failure"])
            .env("EEX_FUZZ_GUARD_CHILD", "1")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        return;
    }
    let mut limits = guard::Limits::DEFAULT;
    limits.time_base = Duration::from_millis(50);
    let dir = std::env::temp_dir();
    let run = |f: fn(&[u8])| guard::execute("guard", f, b"x", &limits, &dir).failure;
    assert!(run(|_| {}).is_none());
    assert!(
        matches!(run(|_| panic!("boom")), Some(guard::Failure::Panic(m)) if m.contains("boom"))
    );
    assert!(matches!(
        run(|_| {
            // Bounded by the clock only so a broken guard cannot hang the test.
            let start = Instant::now();
            for n in 0u64.. {
                if std::hint::black_box(n) == 50_000_000 || start.elapsed().as_secs() > 60 {
                    break;
                }
            }
        }),
        Some(guard::Failure::Slow { .. })
    ));
    // Waiting for a turn on a busy machine is not the parser's time.
    assert!(run(|_| std::thread::sleep(Duration::from_millis(120))).is_none());
    // The normal time limit: a busy machine can take 50 ms to fill the memory,
    // and slow is reported first.
    let blowup: fn(&[u8]) = |_| drop(std::hint::black_box(vec![1u8; 32 << 20]));
    let normal = guard::Limits::DEFAULT;
    assert!(matches!(
        guard::execute("guard", blowup, b"x", &normal, &dir).failure,
        Some(guard::Failure::Alloc { .. })
    ));
}
