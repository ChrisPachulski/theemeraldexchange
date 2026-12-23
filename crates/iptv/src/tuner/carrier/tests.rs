//! Against `softtuner`, which sends made-up channels grouped as told: that a
//! real device behaves like this is not known.

use std::path::Path;

use softtuner::{Channel as Soft, Event as Truth, WholeFrequency};

use super::*;
use crate::tuner::live_tests::App;

const F1: u64 = 473_000_000;
const F2: u64 = 479_000_000;

fn file(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("synth.ts");
    let av = softtuner::synth::build(&softtuner::synth::Spec::default());
    std::fs::write(&path, av).unwrap();
    path
}

fn on(number: &str, file: &Path, frequency: u64, program: u16) -> Soft {
    Soft {
        frequency: Some(frequency),
        program: Some(program),
        ..Soft::new(number, number, file)
    }
}

fn drm(c: Soft) -> Soft {
    Soft {
        file: None,
        drm: true,
        ..c
    }
}

fn lineup(channels: Vec<Soft>, whole_frequency: WholeFrequency) -> softtuner::Config {
    softtuner::Config {
        channels,
        whole_frequency,
        tuner_count: 2,
        ..Default::default()
    }
}

/// What was asked of the tuner so far.
fn tuned(app: &App) -> Vec<String> {
    let all = app.tuner.ground_truth().events();
    all.into_iter()
        .filter_map(|e| match e {
            Truth::Connect { channel, .. } => Some(channel),
            _ => None,
        })
        .collect()
}

async fn learn_all(app: &App) {
    for _ in 0..8 {
        app.tuners().learn(&app.state.pool).await.unwrap();
        eventually("the learner's tuner is free", || {
            app.tuner.tuners().iter().all(Option::is_none)
        })
        .await;
    }
}

async fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..400 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}");
}

async fn states(app: &App) -> Vec<(i64, String)> {
    sqlx::query_as("SELECT frequency, state FROM tuner_frequencies ORDER BY frequency")
        .fetch_all(&app.state.pool)
        .await
        .unwrap()
}

/// A recorder's reader of `number`.
async fn record(app: &App, number: &str) -> super::super::hub::Reader {
    let db = &app.state.pool;
    let ch = app.tuners().candidates(db, app.id(number)).await.unwrap();
    let holder = format!("record:{number}");
    app.tuners().record(&ch[0], &holder, Join::Oldest).unwrap()
}

async fn some_data(r: &mut super::super::hub::Reader, bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let read = async {
        while out.len() < bytes {
            if let Event::Data(d) = r.next().await.unwrap() {
                out.extend_from_slice(&d.bytes);
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("data");
    out
}

/// A second of what the software tuner sends for `/auto/ch<F1>`.
async fn whole(channels: Vec<Soft>, how: WholeFrequency) -> Vec<u8> {
    let app = App::start(lineup(channels, how), &[]).await;
    let url = format!("{}/auto/ch{F1}?duration=1", app.tuner.stream_base());
    let http = emerald_fetch::InternalFetcher::builder()
        .origin(&url)
        .build()
        .unwrap();
    let r = http.get(&url).send().await.unwrap();
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap().to_vec()
}

#[tokio::test]
async fn a_whole_frequency_is_taken_apart_by_programme() {
    let dir = tempfile::tempdir().unwrap();
    let f = file(dir.path());
    let data = whole(
        vec![
            on("5.1", &f, F1, 1),
            on("5.2", &f, F1, 4),
            on("7.1", &f, F2, 1),
        ],
        WholeFrequency::All,
    )
    .await;
    let mut split = Splitter::new(HashSet::new());
    let mut out: BTreeMap<u16, Vec<u8>> = BTreeMap::new();
    for chunk in data.chunks(1000) {
        for (n, b) in split.push(chunk, &[1, 4]).unwrap() {
            out.entry(n).or_default().extend(b);
        }
    }
    assert!(split.described());
    let numbers: Vec<_> = (split.channels().iter())
        .map(|c| (c.major, c.minor, c.program_number))
        .collect();
    assert_eq!(numbers, [(5, 1, 1), (5, 2, 4)]);
    let mut streams = Vec::new();
    for part in out.values() {
        let r = softtuner::ts::analyze(part);
        assert_eq!((r.sync_errors, r.cc_errors), (0, 0));
        // Its tables, picture and sound, and the broadcast's own tables.
        assert_eq!(r.pids.len(), 5, "{:?}", r.pids);
        assert!(r.max_pcr_step() < 0.1, "nothing of it is missing");
        let mut own = super::super::ts::Indexer::default();
        own.push(part);
        assert!(own.has_programme());
        streams.push((own.video_pid(), own.audio_pid()));
    }
    assert_ne!(streams[0], streams[1]);
}

#[tokio::test]
async fn anything_protected_ends_it() {
    let dir = tempfile::tempdir().unwrap();
    let f = file(dir.path());
    let push = |data: &[u8], numbers: &[Number]| {
        Splitter::new(numbers.iter().copied().collect()).push(data, &[1])
    };
    let clear = vec![on("5.1", &f, F1, 1), on("5.2", &f, F1, 2)];
    let data = whole(clear.clone(), WholeFrequency::All).await;
    assert!(push(&data, &[(9, 9)]).is_ok());
    // The lineup says one of its channels is protected.
    assert_eq!(push(&data, &[(5, 2)]), Err(Bad::Protected));
    // A single packet with its scrambling bits set; not when it came damaged.
    for (flag, want) in [(0, Err(Bad::Protected)), (0x80, Ok(()))] {
        let mut d = data.clone();
        let at = 200 * PACKET;
        d[at + 1] |= flag;
        d[at + 3] |= 0x80;
        assert_eq!(push(&d, &[]).map(|_| ()), want);
    }
    // The broadcast says so in its tables.
    let mut with = clear;
    with.push(drm(on("9.9", &f, F1, 3)));
    let data = whole(with, WholeFrequency::All).await;
    assert_eq!(push(&data, &[]), Err(Bad::Protected));
    // Filtered to one programme.
    let data = whole(
        vec![on("5.1", &f, F1, 1), on("5.2", &f, F1, 2)],
        WholeFrequency::FirstOnly,
    )
    .await;
    assert_eq!(push(&data, &[]), Err(Bad::Single));
}

proptest::proptest! {
    /// Noise that looks like a multiplex: whole packets, table PIDs, sections
    /// with a right checksum and any content.
    #[test]
    fn no_damaged_frequency_breaks_the_splitter(
        parts in proptest::collection::vec(
            (0u8..5, proptest::collection::vec(proptest::num::u8::ANY, 0..170)), 1..60),
        step in 1usize..700,
    ) {
        let mut d = Vec::new();
        for (n, (kind, mut body)) in parts.into_iter().enumerate() {
            let pid = [0u16, 0x20, 0x21, 0x1FFB, 1][kind as usize];
            if body.len() >= 8 {
                let len = body.len() + 1;
                (body[0], body[1], body[2]) = ([0, 2, 2, 0xC8, 1][kind as usize], 0xB0, len as u8);
            }
            body.extend(crc32(&body).to_be_bytes());
            let mut p = vec![SYNC, 0x40 | (pid >> 8) as u8, pid as u8, 0x10 | n as u8 & 15, 0];
            p.extend(body);
            p.resize(PACKET, 0xFF);
            d.extend(p);
        }
        let mut s = Splitter::new(HashSet::new());
        for c in d.chunks(step) {
            if s.push(c, &[1, 2, 0x0101]).is_err() {
                break;
            }
            s.tables(1);
        }
    }
}

#[test]
fn a_conditional_access_descriptor_is_found_wherever_it_stands() {
    assert!(conditional_access(&[0x05, 1, 7, 0x09, 2, 0, 1]));
    assert!(!conditional_access(&[0x05, 3, 0x09, 2, 0]));
    assert!(!conditional_access(&[]));
}

#[tokio::test(flavor = "multi_thread")]
async fn channels_of_one_frequency_share_a_tuner_once_it_is_known_to_work() {
    let dir = tempfile::tempdir().unwrap();
    let f = file(dir.path());
    let cfg = lineup(
        vec![
            on("5.1", &f, F1, 1),
            on("5.2", &f, F1, 2),
            on("7.1", &f, F2, 1),
            on("7.2", &f, F2, 2),
        ],
        WholeFrequency::All,
    );
    let app = App::start(cfg, &[("IPTV_TUNER_WHOLE", "1"), ("IPTV_TUNER_WARM", "3")]).await;
    learn_all(&app).await;
    let whole = |f: u64| (f as i64, "whole".to_string());
    assert_eq!(states(&app).await, [whole(F1), whole(F2)]);
    // One tune found each frequency, one looked at it.
    let before = tuned(&app);
    assert_eq!(before.len(), 4, "{before:?}");

    let mut a = record(&app, "5.1").await;
    let mut b = record(&app, "5.2").await;
    let mut c = record(&app, "7.2").await;
    for r in [&mut a, &mut b, &mut c] {
        let data = some_data(r, 20_000).await;
        // Behind the tables every reader gets first.
        let r = softtuner::ts::analyze(&data[2 * PACKET..]);
        assert_eq!((r.sync_errors, r.cc_errors), (0, 0));
    }
    assert_eq!(app.tuners().leases.in_use("50F7C0DE"), 2);
    let mut now = tuned(&app)[before.len()..].to_vec();
    now.sort();
    assert_eq!(now, [format!("ch{F1}"), format!("ch{F2}")]);
    // Its other channels are kept warm for nothing.
    drop((b, c));
    let _viewer = app
        .tuners()
        .leases
        .join("50F7C0DE", app.id("5.1"), Purpose::Live, "live:1")
        .unwrap();
    app.tuners().warm(&app.state.pool).await.unwrap();
    assert!(
        app.tuners()
            .warmer
            .held("50F7C0DE")
            .contains(&app.id("5.2"))
    );
    // One goes, the other is not disturbed.
    some_data(&mut a, 100_000).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn where_it_does_not_work_every_channel_is_tuned_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let f = file(dir.path());
    let two = || vec![on("5.1", &f, F1, 1), on("5.2", &f, F1, 2)];
    let env = [("IPTV_TUNER_WHOLE", "1"), ("IPTV_TUNER_WARM", "0")];
    for (how, why) in [
        (WholeFrequency::Refuse, "refused"),
        (WholeFrequency::FirstOnly, "single"),
    ] {
        let app = App::start(lineup(two(), how), &env).await;
        learn_all(&app).await;
        assert_eq!(states(&app).await, [(F1 as i64, why.to_string())]);
        let before = tuned(&app).len();
        some_data(&mut record(&app, "5.1").await, 20_000).await;
        assert_eq!(tuned(&app)[before..], ["5.1"]);
    }
    // Off, which is the default: nobody even looks.
    let app = App::start(lineup(two(), WholeFrequency::All), &[]).await;
    learn_all(&app).await;
    assert!(tuned(&app).is_empty() && states(&app).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_frequency_with_something_protected_is_left_alone_for_good() {
    let dir = tempfile::tempdir().unwrap();
    let f = file(dir.path());
    let env = [("IPTV_TUNER_WHOLE", "1"), ("IPTV_TUNER_WARM", "0")];
    // `opened`: how often the whole frequency was opened to find out. A
    // protected entry of the same station is reason enough not to.
    for (number, opened) in [("5.3", 0), ("9.9", 1)] {
        let cfg = lineup(
            vec![
                on("5.1", &f, F1, 1),
                on("5.2", &f, F1, 2),
                drm(on(number, &f, F1, 3)),
            ],
            WholeFrequency::All,
        );
        let app = App::start(cfg, &env).await;
        learn_all(&app).await;
        let protected = [(F1 as i64, "protected".to_string())];
        assert_eq!(states(&app).await, protected);
        // A scan does not change that, nor does anything that passes later.
        let db = &app.state.pool;
        store::forget_frequencies(db, "50F7C0DE").await.unwrap();
        store::tested(
            db,
            "50F7C0DE",
            F1 as i64,
            Ok(&BTreeMap::from([((5, 1), 1)])),
        )
        .await
        .unwrap();
        app.tuners().load_whole(db).await.unwrap();
        assert_eq!(states(&app).await, protected);
        some_data(&mut record(&app, "5.1").await, 20_000).await;
        let whole = format!("ch{F1}");
        assert_eq!(
            tuned(&app).iter().filter(|c| **c == whole).count(),
            opened,
            "{number}"
        );
    }
}

/// The broadcaster moved a channel since the frequency was looked at.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_that_is_no_longer_there_goes_on_with_its_own_tuner() {
    let dir = tempfile::tempdir().unwrap();
    let f = file(dir.path());
    let cfg = lineup(
        vec![on("5.1", &f, F1, 1), on("5.2", &f, F1, 2)],
        WholeFrequency::All,
    );
    let env = [("IPTV_TUNER_WHOLE", "1"), ("IPTV_TUNER_WARM", "0")];
    let app = App::start(cfg, &env).await;
    let db = &app.state.pool;
    remember(&app.tuners().hubs, db.clone());
    let old = BTreeMap::from([((5, 1), 1), ((5, 2), 99)]);
    store::tested(db, "50F7C0DE", F1 as i64, Ok(&old))
        .await
        .unwrap();
    app.tuners().load_whole(db).await.unwrap();

    let mut a = record(&app, "5.1").await;
    some_data(&mut a, 20_000).await;
    let mut b = record(&app, "5.2").await;
    some_data(&mut b, 20_000).await;
    // The one that was fine goes on too.
    some_data(&mut a, 100_000).await;
    let mut now = tuned(&app);
    now.sort();
    assert_eq!(now, ["5.1", "5.2", &format!("ch{F1}")]);
    for _ in 0..100 {
        if states(&app).await == [(F1 as i64, "missing".to_string())] {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{:?}", states(&app).await);
}
