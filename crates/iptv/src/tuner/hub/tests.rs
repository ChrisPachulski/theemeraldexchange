//! The ring and its readers, fed by hand; the upstream task against the
//! in-crate mock device.

use super::*;
use crate::tuner::pool::Purpose;
use crate::tuner::testsupport::{MockTuner, entry};
use crate::tuner::ts::PACKET;
use crate::tuner::ts::tests::Mux;

pub(crate) fn channel(url: &str) -> TunerChannel {
    TunerChannel {
        stream_id: 9_000_100_005_001,
        device_id: "A".into(),
        guide_number: "5.1".into(),
        name: "TEST".into(),
        url: url.into(),
        video_codec: Some("MPEG2".into()),
        audio_codec: Some("AC3".into()),
        hd: true,
        atsc3: false,
    }
}

/// A hub and the bytes pushed into it so far.
struct Rig {
    hub: Arc<Hub>,
    mux: Mux,
    sent: Vec<u8>,
    gop: usize,
}

impl Rig {
    fn new(limits: Limits) -> Rig {
        Rig {
            hub: Hub::new(channel("http://127.0.0.1:9/x"), limits),
            mux: Mux::default(),
            sent: Vec::new(),
            gop: 0,
        }
    }

    fn push(&mut self) {
        self.push_as(true, true);
    }

    fn push_as(&mut self, interlaced: bool, five_one: bool) {
        self.mux.gop(interlaced, five_one);
        let b = std::mem::take(&mut self.mux.out);
        self.gop = b.len();
        self.hub.push(&b);
        self.sent.extend(b);
    }
}

/// Everything a reader has for us now: bytes (tables it was given in front
/// left out) and the other events with the byte count they came at.
fn drain(r: &mut Reader) -> (Vec<u8>, Vec<(usize, Event)>) {
    let (mut data, mut other) = (Vec::new(), Vec::new());
    while let Some(ev) = r.ready() {
        match ev {
            Event::Data(d) => {
                assert_eq!(d.bytes.len() % PACKET, 0);
                data.extend_from_slice(&d.bytes);
            }
            ev => other.push((data.len(), ev)),
        }
    }
    (data, other)
}

fn gaps(events: &[(usize, Event)]) -> Vec<&Gap> {
    events
        .iter()
        .filter_map(|(_, e)| match e {
            Event::Gap(g) => Some(g),
            _ => None,
        })
        .collect()
}

const TABLES: usize = 2 * PACKET;
/// What a group has before its I picture: the tables and two packets of sound.
const LEAD: usize = TABLES + 2 * PACKET;

#[tokio::test(start_paused = true)]
async fn a_reader_starts_at_a_picture_with_the_tables_and_then_follows_live() {
    let mut rig = Rig::new(Limits::default());
    let mut early = rig.hub.reader(Join::Latest, false);
    assert!(early.ready().is_none(), "nothing to start at yet");
    for _ in 0..10 {
        rig.push();
        tokio::time::advance(Duration::from_millis(500)).await;
    }
    let mut latest = rig.hub.reader(Join::Latest, false);
    let (data, events) = drain(&mut latest);
    let tail = &rig.sent[rig.sent.len() - rig.gop..];
    assert_eq!(data, [&tail[..TABLES], &tail[LEAD..]].concat());
    let (0, Event::Format(key)) = &events[0] else {
        panic!("{events:?}");
    };
    assert_eq!(key.info.audio.unwrap().channels, 6);
    assert!(key.info.video.unwrap().interlaced && events.len() == 1);
    // Two seconds back.
    let mut behind = rig.hub.reader(Join::Within(Duration::from_secs(2)), false);
    assert_eq!(drain(&mut behind).0.len(), TABLES + 4 * rig.gop - LEAD);
    // Less than the time between two pictures: the newest.
    let mut close = rig.hub.reader(Join::Within(Duration::ZERO), false);
    assert_eq!(drain(&mut close).0, data);
    drop(close);
    // Further back than there is: from the first picture.
    let mut all = rig.hub.reader(Join::Within(Duration::from_secs(60)), false);
    assert_eq!(drain(&mut all).0[TABLES..], rig.sent[LEAD..]);
    assert_eq!(drain(&mut early).0, data, "it joins when it asks");

    rig.push();
    let new = rig.sent[rig.sent.len() - rig.gop..].to_vec();
    for r in [&mut latest, &mut behind, &mut all] {
        assert_eq!(drain(r).0, new);
    }
    assert_eq!(rig.hub.status().readers, 4);
    drop((latest, behind));
    assert_eq!(rig.hub.status().readers, 2);
}

#[tokio::test(start_paused = true)]
async fn a_slow_viewer_skips_ahead_to_a_picture_and_holds_nobody_up() {
    let mut rig = Rig::new(Limits {
        keep: Duration::from_secs(4),
        ..Limits::default()
    });
    rig.push();
    let mut slow = rig.hub.reader(Join::Latest, false);
    let mut quick = rig.hub.reader(Join::Latest, false);
    drain(&mut slow);
    let mut got = drain(&mut quick).0.len();
    for _ in 0..40 {
        tokio::time::advance(Duration::from_millis(500)).await;
        rig.push();
        let (data, events) = drain(&mut quick);
        got += data.len();
        assert!(events.is_empty(), "{events:?}");
    }
    assert_eq!(
        got,
        TABLES + rig.sent.len() - LEAD,
        "the quick one missed nothing"
    );
    // The ring is bounded by time whatever the slow one does.
    assert!(rig.hub.status().buffered_ms <= 4_000);
    let (data, events) = drain(&mut slow);
    let g = gaps(&events);
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].reason, GapReason::Overrun);
    // It continues two seconds back, at a picture, and says what it skipped.
    assert_eq!(data.len(), 5 * rig.gop - LEAD);
    assert_eq!(
        g[0].lost_bytes as usize + data.len() + rig.gop,
        rig.sent.len()
    );
}

#[tokio::test(start_paused = true)]
async fn a_recording_loses_nothing_until_the_hard_limit_and_is_told_exactly_what_then() {
    let mut rig = Rig::new(Limits::default());
    rig.push();
    let gop = rig.gop;
    let mut rig = Rig::new(Limits {
        keep: Duration::from_secs(1),
        max_bytes: 4 * gop,
        max_bytes_recording: 20 * gop,
    });
    rig.push();
    let mut rec = rig.hub.reader(Join::Oldest, true);
    assert_eq!(
        drain(&mut rec).0.len(),
        gop + TABLES,
        "tables, then all of it"
    );
    // Far more than a viewer's ring, less than the hard limit.
    for _ in 0..15 {
        tokio::time::advance(Duration::from_secs(1)).await;
        rig.push();
    }
    let (data, events) = drain(&mut rec);
    assert_eq!(data, rig.sent[gop..]);
    assert!(gaps(&events).is_empty());
    // Once it has caught up the ring shrinks again.
    rig.push();
    drain(&mut rec);
    rig.push();
    assert!(rig.hub.status().buffered_bytes <= 5 * gop);
    drain(&mut rec);

    // Past the limit bytes go, every one of them accounted for.
    let before = rig.sent.len();
    for _ in 0..30 {
        rig.push();
    }
    assert!(rig.hub.status().buffered_bytes <= 20 * gop);
    let (data, events) = drain(&mut rec);
    let g = gaps(&events);
    assert_eq!(g.len(), 1);
    assert_eq!((g[0].reason, events[0].0), (GapReason::Overrun, 0));
    assert_eq!(
        g[0].lost_bytes as usize + data.len(),
        rig.sent.len() - before
    );
    assert_eq!(data, rig.sent[rig.sent.len() - data.len()..]);
    assert!(g[0].from <= g[0].to);
}

/// Packets missing from `data` by the numbers its packets carry.
fn missing(data: &[u8]) -> u64 {
    let mut ix = Indexer::default();
    ix.push(data);
    ix.counters.cc_errors
}

#[tokio::test(start_paused = true)]
async fn tables_put_in_front_do_not_look_like_a_lost_packet() {
    // A reader that is behind several tables when it starts.
    let mut rig = Rig::new(Limits::default());
    for _ in 0..3 {
        rig.push();
    }
    let mut rec = rig.hub.reader(Join::Oldest, true);
    let mut view = rig.hub.reader(Join::Within(Duration::from_secs(60)), false);
    let (data, _) = drain(&mut rec);
    assert_eq!(data[TABLES..], rig.sent);
    assert_eq!(missing(&data), 0);
    assert_eq!(missing(&drain(&mut view).0), 0);
    // One that starts at the newest picture, and gets the next tables later.
    let mut late = rig.hub.reader(Join::Latest, false);
    let mut data = drain(&mut late).0;
    rig.push();
    data.extend(drain(&mut late).0);
    assert_eq!(missing(&data), 0);

    // One that had some of the stream before its first tables came, two of
    // each at once.
    let mut rig = Rig::new(Limits::default());
    let mut rec = rig.hub.reader(Join::Oldest, true);
    rig.mux.picture(false, true, 400);
    let head = std::mem::take(&mut rig.mux.out);
    rig.hub.push(&head);
    let mut data = drain(&mut rec).0;
    assert_eq!(data, head);
    rig.mux.tables(0x81);
    rig.mux.tables(0x81);
    let rest = std::mem::take(&mut rig.mux.out);
    rig.hub.push(&rest);
    data.extend(drain(&mut rec).0);
    assert_eq!(data[head.len() + TABLES..], rest);
    assert_eq!(missing(&data), 0);
}

#[tokio::test(start_paused = true)]
async fn a_lost_connection_is_a_gap_and_a_viewer_waits_for_the_next_picture() {
    let mut rig = Rig::new(Limits::default());
    rig.push();
    let mut rec = rig.hub.reader(Join::Oldest, true);
    let mut view = rig.hub.reader(Join::Latest, false);
    drain(&mut rec);
    drain(&mut view);
    rig.hub.lost();
    assert_eq!(rig.hub.phase(), Phase::Reconnecting);
    assert!(rec.ready().is_none(), "no gap before something follows it");
    // The new connection starts in the middle of a picture group.
    rig.mux.picture(false, true, 400);
    rig.mux.picture(false, true, 400);
    let rest = std::mem::take(&mut rig.mux.out);
    rig.hub.push(&rest);
    let (data, events) = drain(&mut rec);
    assert_eq!((data, gaps(&events).len()), (rest, 1));
    assert_eq!(gaps(&events)[0].reason, GapReason::Upstream);
    assert!(view.ready().is_none(), "nothing to decode from yet");
    rig.push();
    let (data, events) = drain(&mut view);
    assert_eq!(gaps(&events).len(), 1);
    assert_eq!(data.len(), rig.gop - LEAD);
    let (data, events) = drain(&mut rec);
    assert_eq!((data.len(), events.len()), (rig.gop, 0), "told once");
    // Someone who comes now starts after the gap.
    let mut late = rig.hub.reader(Join::Within(Duration::from_secs(60)), false);
    let (data, events) = drain(&mut late);
    assert_eq!(
        (data.len(), gaps(&events).len()),
        (TABLES + rig.gop - LEAD, 0)
    );
}

#[tokio::test(start_paused = true)]
async fn a_reader_can_be_stopped_at_a_picture_and_sent_on_from_there() {
    let mut rig = Rig::new(Limits::default());
    rig.push();
    let mut r = rig.hub.reader(Join::Latest, false);
    let first = drain(&mut r).0;
    let from = r.position().unwrap();
    assert_eq!(rig.hub.key_from(from), None, "none has come yet");
    rig.push();
    rig.push();
    let key = rig.hub.key_from(from).unwrap();
    r.stop_at(key.offset);
    let before = drain(&mut r).0;
    assert_eq!(r.position(), Some(key.offset));
    assert!(r.ready().is_none());
    // The next encoder continues at that very picture, tables first.
    r.seek(key.offset);
    let (after, events) = drain(&mut r);
    assert_eq!(events[0], (0, Event::Format(key)));
    let start = rig.sent.len() - (first.len() - TABLES + before.len() + after.len() - TABLES);
    assert_eq!(
        rig.sent[start..],
        [&first[TABLES..], &before[..], &after[TABLES..]].concat()
    );
}

#[tokio::test(start_paused = true)]
async fn a_new_format_is_announced_at_its_picture() {
    let mut rig = Rig::new(Limits::default());
    rig.push();
    let mut r = rig.hub.reader(Join::Within(Duration::from_secs(60)), false);
    rig.push_as(false, true);
    rig.push_as(false, false);
    rig.push_as(false, false);
    let (data, events) = drain(&mut r);
    let formats: Vec<(usize, bool, u8)> = events
        .iter()
        .filter_map(|(at, e)| match e {
            Event::Format(k) => Some((
                *at,
                k.info.video.unwrap().interlaced,
                k.info.audio.unwrap().channels,
            )),
            _ => None,
        })
        .collect();
    // Group 2 is progressive, and its sound turned stereo is known by the
    // picture that starts group 4. `at` counts from the first picture, and
    // the tables given in front.
    let at = |group: usize| TABLES + group * rig.gop;
    assert_eq!(
        formats,
        [(0, true, 6), (at(1), false, 6), (at(3), false, 2)]
    );
    let Event::Format(k) = &events[1].1 else {
        panic!()
    };
    // A relaunch goes back to exactly that picture.
    r.seek(k.offset);
    let (again, _) = drain(&mut r);
    assert_eq!(again[TABLES..], data[at(1)..]);
}

#[tokio::test]
async fn an_ended_hub_ends_its_readers() {
    let mut rig = Rig::new(Limits::default());
    rig.push();
    let mut r = rig.hub.reader(Join::Latest, false);
    let hub = rig.hub.clone();
    let t = tokio::spawn(async move { while r.next().await.is_some() {} });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!t.is_finished());
    hub.close();
    t.await.unwrap();
}

// ---- the upstream task ------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_broadcast_that_breaks_the_parser_costs_that_piece_and_nothing_else() {
    let mut rig = Rig::new(Limits::default());
    rig.push();
    let mut view = rig.hub.reader(Join::Latest, false);
    let mut record = rig.hub.reader(Join::Oldest, true);
    drain(&mut view);
    drain(&mut record);
    rig.hub.push(crate::tuner::ts::tests::POISON);
    rig.push();
    rig.push();
    for r in [&mut view, &mut record] {
        let (data, events) = drain(r);
        assert_eq!(gaps(&events).len(), 1, "and it is told");
        assert!(data.len() >= rig.gop);
    }
    assert!(
        rig.hub.key_from(rig.gop as u64).is_some(),
        "offsets still fit"
    );
    // Leaving, and joining, still work.
    drop(view);
    assert_eq!(rig.hub.status().readers, 1);
    assert!(rig.hub.reader(Join::Latest, false).ready().is_some());
}

#[tokio::test]
async fn a_hub_whose_task_panics_gives_its_tuner_back() {
    let (hubs, pool, _dev, ch) = hubs(1).await;
    let lease = pool
        .join("A", ch.stream_id, Purpose::Live, "live:1")
        .unwrap();
    let hub = Hub::new(ch.clone(), Limits::default());
    let (reg, h) = (hubs.0.clone(), hub.clone());
    reg.hubs
        .lock()
        .unwrap()
        .insert(("A".into(), ch.stream_id), hub.clone());
    pool.wait_slot("A", Unit::Channel(ch.stream_id), Duration::ZERO)
        .await;
    let died = tokio::spawn(async move {
        let _guard = Unwound {
            reg,
            hub: h.clone(),
            done: false,
        };
        let _held = h.st.lock().unwrap();
        panic!("made to");
    })
    .await;
    assert!(died.is_err());
    assert!(hub.is_closed() && hubs.get("A", ch.stream_id).is_none());
    drop(lease);
    assert_eq!(pool.in_use("A"), 0);
    // The next viewer gets a new one that works.
    let _lease = pool
        .join("A", ch.stream_id, Purpose::Live, "live:2")
        .unwrap();
    let next = hubs.open(&ch);
    until("data again", || next.phase() == Phase::Live).await;
}

async fn hubs(tuners: usize) -> (Hubs, TunerPool, MockTuner, TunerChannel) {
    let dev = MockTuner::start(
        "A",
        tuners,
        serde_json::json!([
            entry("5.1", "TEST", "MPEG2", "AC3"),
            entry("8.1", "B", "MPEG2", "AC3")
        ]),
    )
    .await;
    let pool = TunerPool::new(None);
    pool.set_capacity("A", tuners);
    let ch = channel(&dev.stream_url("5.1"));
    let hubs = Hubs::new(pool.clone(), DeviceClient::new(), Limits::default());
    (hubs, pool, dev, ch)
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..500 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

#[tokio::test]
async fn one_connection_serves_every_holder_and_ends_with_the_last() {
    let (hubs, pool, dev, ch) = hubs(1).await;
    let id = ch.stream_id;
    let a = pool.join("A", id, Purpose::Live, "live:a").unwrap();
    let mut ra = hubs.open(&ch).reader(Join::Latest, false);
    assert!(ra.next().await.is_some());
    let b = pool.join("A", id, Purpose::Record, "record:b").unwrap();
    let mut rb = hubs.open(&ch).reader(Join::Oldest, true);
    assert!(rb.next().await.is_some());
    assert_eq!((dev.active(), dev.stream_hits().len()), (1, 1));
    assert_eq!(pool.in_use("A"), 1);
    assert_eq!(hubs.status("A")[0].purpose, Some(Purpose::Record));
    drop(a);
    tokio::time::sleep(GRACE + Duration::from_millis(200)).await;
    assert_eq!(dev.active(), 1, "the recording still reads");
    drop(b);
    until("the device connection closes", || dev.active() == 0).await;
    while rb.next().await.is_some() {}
    until("the hub is gone", || hubs.status("A").is_empty()).await;
}

#[tokio::test]
async fn a_cut_connection_is_made_again_and_readers_go_on() {
    let (hubs, pool, dev, ch) = hubs(1).await;
    let _lease = pool.join("A", ch.stream_id, Purpose::Live, "x").unwrap();
    let mut rec = hubs.open(&ch).reader(Join::Oldest, true);
    while !matches!(rec.next().await, Some(Event::Data(_))) {}
    dev.cut();
    let gap = loop {
        match rec.next().await.unwrap() {
            Event::Gap(g) => break g,
            _ => continue,
        }
    };
    assert_eq!(gap.reason, GapReason::Upstream);
    assert!(matches!(rec.next().await, Some(Event::Data(_))));
    assert_eq!(dev.stream_hits().len(), 2);
    assert_eq!(hubs.status("A")[0].reconnects, 1);
}

#[tokio::test]
async fn a_warm_channel_gives_its_tuner_up_and_the_viewer_never_sees_an_805() {
    let (hubs, pool, dev, ch) = hubs(1).await;
    let warm = pool
        .join("A", ch.stream_id, Purpose::Warm, "warm:1")
        .unwrap();
    let warm_hub = hubs.open(&ch);
    until("the warm channel is up", || dev.active() == 1).await;
    // A second warm hold takes nothing from it.
    let other = TunerChannel {
        stream_id: 9_000_100_008_001,
        url: dev.stream_url("8.1"),
        ..ch.clone()
    };
    assert!(
        pool.join("A", other.stream_id, Purpose::Warm, "warm:2")
            .is_err()
    );
    assert_eq!(pool.free("A"), 0);

    let asked = Instant::now();
    let _live = pool
        .join("A", other.stream_id, Purpose::Live, "live:1")
        .unwrap();
    let hub = hubs.open(&other);
    let mut r = hub.reader(Join::Latest, false);
    while !matches!(r.next().await, Some(Event::Data(_))) {}
    assert!(
        asked.elapsed() < Duration::from_millis(400),
        "{:?}",
        asked.elapsed()
    );
    assert!(warm_hub.is_closed() && hub.refusal().is_none());
    assert_eq!(dev.active(), 1);
    // The old hold is worth nothing now, and dropping it hurts nobody.
    drop(warm);
    assert_eq!(pool.in_use("A"), 1);
}

#[tokio::test]
async fn a_device_another_app_uses_is_reported_and_tried_again() {
    let (hubs, pool, dev, ch) = hubs(1).await;
    dev.occupy(1);
    let _lease = pool.join("A", ch.stream_id, Purpose::Live, "x").unwrap();
    let hub = hubs.open(&ch);
    until("the refusal is known", || {
        hub.refusal() == Some(StreamRefusal::AllTunersInUse)
    })
    .await;
    dev.occupy(0);
    until("it plays after all", || {
        hub.phase() == Phase::Live && hub.refusal().is_none()
    })
    .await;
}
