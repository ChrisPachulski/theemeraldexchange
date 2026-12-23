//! `fuzz-stable <target|all> [seconds] [seed]`: the stable engine for as long
//! as it is given. One JSON line per target; exit 1 when anything failed, with
//! each input saved under `fuzz/artifacts/<target>/`.
//! `fuzz-stable --list` names the targets; `fuzz-stable --emit <target> <dir>
//! <count>` writes generated inputs, to start a libFuzzer corpus from.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emerald_fuzz::{corpus, engine::Rng, guard, runner, targets};

#[global_allocator]
static ALLOC: guard::Counting = guard::Counting;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str);
    match arg(0) {
        None | Some("--help") => {
            eprintln!(
                "usage: fuzz-stable <target|all> [seconds] [seed] | --list | --emit <target> <dir> <count>"
            );
            std::process::exit(2);
        }
        Some("--list") => {
            for t in targets::ALL {
                println!("{}", t.name);
            }
        }
        Some("--emit") => {
            let target = named(arg(1).unwrap_or_default());
            let dir = std::path::PathBuf::from(arg(2).expect("a directory"));
            let count: usize = arg(3).and_then(|n| n.parse().ok()).unwrap_or(64);
            std::fs::create_dir_all(&dir).expect("create the directory");
            let mut rng = Rng::new(1);
            let mut inputs: Vec<Vec<u8>> =
                runner::stored(target).into_iter().map(|(_, b)| b).collect();
            inputs.extend((0..count).map(|_| runner::generate(target, &mut rng)));
            for i in inputs {
                std::fs::write(dir.join(corpus::hash_name(&i)), i).expect("write a seed");
            }
        }
        Some(which) => {
            let secs: u64 = arg(1).and_then(|n| n.parse().ok()).unwrap_or(60);
            let seed = arg(2).and_then(|n| n.parse().ok()).unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(1, |d| d.as_nanos() as u64)
            });
            let list: Vec<&targets::Target> = if which == "all" {
                targets::ALL.iter().collect()
            } else {
                which.split(',').map(named).collect()
            };
            let mut failed = false;
            for t in list {
                failed |= !run(t, secs, seed);
            }
            std::process::exit(i32::from(failed));
        }
    }
}

fn named(name: &str) -> &'static targets::Target {
    targets::find(name).unwrap_or_else(|| {
        eprintln!("no target {name:?}; --list names them");
        std::process::exit(2);
    })
}

fn run(t: &targets::Target, secs: u64, seed: u64) -> bool {
    let artifacts = corpus::fuzz_dir().join("artifacts").join(t.name);
    let r = runner::run(
        t,
        &runner::Options {
            seed,
            time: Duration::from_secs(secs),
            max_execs: u64::MAX,
            artifacts: artifacts.clone(),
        },
    );
    println!(
        "{{\"target\":\"{}\",\"engine\":\"stable\",\"seed\":{seed},\"executions\":{},\"seconds\":{:.1},\"max_ms\":{:.1},\"max_heap_bytes\":{},\"failures\":{}}}",
        t.name,
        r.execs,
        r.secs,
        r.max_ms,
        r.max_peak,
        r.found.len()
    );
    for f in &r.found {
        let _ = std::fs::create_dir_all(&artifacts);
        let path = artifacts.join(corpus::hash_name(&f.input));
        let _ = std::fs::write(&path, &f.input);
        eprintln!(
            "FAIL {}: {}\n  input: {}",
            t.name,
            f.failure,
            path.display()
        );
    }
    r.found.is_empty()
}
