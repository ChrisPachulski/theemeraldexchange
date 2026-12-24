//! No value from outside reaches ffmpeg, ffprobe or another child process as
//! an option. Every launch site's finished arguments are built here with
//! hostile values in place of each path, name, language, id and URL; and a
//! source scan fails when a process is started anywhere it is not expected.

use std::collections::BTreeMap;
use std::path::Path;

use emerald_fuzz::engine::{NASTY, Rng};
use emerald_fuzz::r#gen;
use media_core::launch::{self, Site};

/// Harmless, and shaped like a YouTube id so the trailer sites build too.
const BENIGN: &str = "MARKERMARKE";

const HOSTILE: &[&str] = &[
    "-i",
    "-y",
    "--help",
    "-",
    "--",
    "-vf",
    "-filter_script",
    "-dQw4w9WgXc",
    "dQw4w9WgXcQ",
    " -i /etc/passwd",
    "a -f null -",
    "a\n-i\n/etc/passwd",
    "a\r\nb",
    "\"",
    "a\" -y \"b",
    "'",
    "it's",
    "';,[x]",
    "$(id)",
    "`id`",
    "a;b|c&d",
    "%2Fetc%2Fpasswd",
    "%00",
    "%05d",
    "@/etc/passwd",
    "@list",
    "concat:/etc/passwd|/etc/shadow",
    "concat:/a",
    "a|http://host.example.test/",
    "file:/etc/passwd",
    "subfile,,start,0,end,99,,:/etc/passwd",
    "pipe:0",
    "data:text/plain,x",
    "http://host.example.test/x",
    "https://u:p@host.example.test/x",
    "http://host.example.test/a b",
    "HTTP://host.example.test/",
    "async:cache:http://host.example.test/",
    "tee:/x",
    "[f=null]-",
    "lavfi",
    "movie=/etc/passwd",
    "../../etc/passwd",
    "/etc/passwd",
    "",
    " ",
    "\\",
    "\\'",
    ":",
    "=",
    "\u{1F600}",
    "e\u{301}",
    "\u{202e}-i",
    "\u{ff0d}i",
];

fn sites(v: &str) -> Vec<Site> {
    let mut s = transcoder::fuzz_api::launch_sites(v);
    s.extend(media_core::fuzz_api::launch_sites(v));
    s.extend(iptv::fuzz_api::launch_sites(v));
    s.extend(gateway::fuzz_api::launch_sites(v));
    s
}

/// The sites whose input is a URL: a value that is not one must be refused by
/// the launch check, which is the outcome in production too.
fn takes_url(name: &str) -> bool {
    matches!(
        name,
        "iptv remux" | "iptv dvr" | "iptv dvr (resume)" | "iptv feed check (live)"
    )
}

/// The shapes a site can take: each list of arguments with every value-bearing
/// position blanked. A hostile value may change only those.
fn shape(site: &Site) -> Vec<Option<String>> {
    site.args
        .iter()
        .map(|a| (!a.contains(BENIGN) && !a.contains("marker")).then(|| a.clone()))
        .collect()
}

fn check(v: &str, benign: &BTreeMap<&'static str, Vec<Vec<Option<String>>>>, refused: &mut usize) {
    for site in sites(v) {
        let fits = |shape: &Vec<Option<String>>| {
            shape.len() == site.args.len()
                && shape
                    .iter()
                    .zip(&site.args)
                    .all(|(want, got)| want.as_ref().is_none_or(|w| w == got))
        };
        assert!(
            benign[site.name].iter().any(fits),
            "{}: {v:?} changed more than its own operand: {:?}",
            site.name,
            site.args
        );
        match site.tool {
            Some(tool) => {
                if let Err(e) = launch::check(tool, &site.args) {
                    assert!(
                        takes_url(site.name),
                        "{}: {v:?}: {e}: {:?}",
                        site.name,
                        site.args
                    );
                    *refused += 1;
                }
            }
            None => {
                // whisper, yt-dlp, ytresolve: where a value sits, no dash.
                let shape = benign[site.name].iter().find(|s| fits(s)).unwrap();
                for (want, got) in shape.iter().zip(&site.args) {
                    assert!(
                        want.is_some() || !got.starts_with('-'),
                        "{}: {got:?}",
                        site.name
                    );
                }
            }
        }
    }
}

#[test]
fn hostile_values_stay_inert_operands_at_every_launch_site() {
    let mut benign: BTreeMap<&'static str, Vec<Vec<Option<String>>>> = BTreeMap::new();
    for site in sites(BENIGN) {
        if let Some(tool) = site.tool {
            let ok = launch::check(tool, &site.args);
            // The bare marker is no URL.
            assert!(ok.is_ok() || takes_url(site.name), "{}: {ok:?}", site.name);
        }
        let s = shape(&site);
        let list = benign.entry(site.name).or_default();
        if !list.contains(&s) {
            list.push(s);
        }
    }
    assert_eq!(benign.len(), 44, "{:?}", benign.keys());
    let mut refused = 0;
    for v in HOSTILE {
        check(v, &benign, &mut refused);
    }
    // And whatever the fuzz grammars think of.
    let mut rng = Rng::new(0xa46);
    for i in 0..300 {
        let v = match i % 3 {
            0 => r#gen::path(&mut rng),
            1 => r#gen::uri(&mut rng),
            _ => NASTY[rng.below(NASTY.len())].to_vec(),
        };
        check(
            &String::from_utf8_lossy(&v).replace('\0', ""),
            &benign,
            &mut refused,
        );
    }
    assert!(refused > 0, "no bad URL was refused, so the check saw none");
}

/// Files allowed to start a process, and how many places in each. ffmpeg and
/// ffprobe start only through `media_core::launch`; the rest are whisper,
/// yt-dlp and eex-ytresolve, whose arguments the test above covers. The ad
/// detector's launch is checked like any other; it only adds a pipe and nice.
/// The self-updater is a separate program that runs docker and the operator's
/// own health command.
const APPROVED: &[(&str, usize)] = &[
    ("gateway/src/trailer.rs", 2),
    ("iptv/src/ad_detect/signal.rs", 1),
    ("media-core/src/launch.rs", 2),
    ("media-core/src/routes/subtitles.rs", 1),
    ("transcoder/src/langid.rs", 1),
    ("updater/src/driver/mod.rs", 1),
    ("updater/src/health.rs", 1),
];

/// `text` without its `#[cfg(test)] mod name { ... }` blocks, which may start
/// what they like. rustfmt closes a top-level block with a lone `}`.
fn without_test_modules(text: &str) -> String {
    let mut out = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let module = |l: &&str| l.contains("mod ") && l.ends_with('{');
        if line == "#[cfg(test)]" && lines.peek().is_some_and(module) {
            lines.by_ref().take_while(|l| *l != "}").for_each(drop);
        } else {
            out.push(line);
        }
    }
    out.join("\n")
}

fn scan(dir: &Path, found: &mut BTreeMap<String, usize>, root: &Path) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let path = e.path();
        // Compiled for tests only, which the gateway's route-table test checks.
        if e.file_name()
            .to_string_lossy()
            .starts_with("livestart_bench")
        {
            continue;
        }
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "tests") {
                scan(&path, found, root);
            }
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.ends_with(".rs")
            || name == "tests.rs"
            || name.ends_with("_test.rs")
            || name.ends_with("_tests.rs")
        {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let code = without_test_modules(&text);
        let n = code
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .map(|l| {
                l.matches("Command::new(").count()
                    + l.matches("CommandExt").count()
                    + l.matches("libc::exec").count()
            })
            .sum();
        if n > 0 {
            found.insert(
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                n,
            );
        }
    }
}

#[test]
fn processes_start_only_where_expected() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = BTreeMap::new();
    for e in std::fs::read_dir(&root).unwrap().flatten() {
        // The harness starts no server process.
        if e.path().join("src").is_dir() && e.file_name() != "fuzz-harness" {
            scan(&e.path().join("src"), &mut found, &root);
        }
    }
    let want: BTreeMap<String, usize> = APPROVED.iter().map(|(f, n)| (f.to_string(), *n)).collect();
    assert_eq!(
        found, want,
        "a process is started outside the approved places; ffmpeg and ffprobe go through media_core::launch"
    );
}
