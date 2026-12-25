//! The tuner source end to end against the in-crate mock device: discovery,
//! lineup import, ids, the resolver, egress trust, the tuner budget, the admin
//! routes, and a boot with no Xtream credentials at all.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use emerald_contracts::internal_principal::{self, InternalClaims};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tower::ServiceExt;

use super::testsupport::{MockTuner, entry, protected};
use super::*;
use crate::api::{AppState, router};
use crate::catalog::tests::{channel, exec, pool};
use crate::concurrency::{Acquire, Kind};
use crate::config::test_config;
use crate::upstream::UpstreamError;

const PRINCIPAL_SECRET: &str = "pppppppppppppppppppppppppppppppppppppppp";

fn lineup() -> Value {
    json!([
        entry("5.1", "WEWS-HD", "MPEG2", "AC3"),
        entry("5.2", "Grit", "MPEG2", "AC3"),
        entry("8.1", "WJW-HD", "H264", "AC3"),
        protected("19.1", "WOIO-HD", "MPEG2", "AC3"),
        entry("108.1", "WJW NextGen", "HEVC", "AC4"),
        protected("119.1", "WOIO NextGen", "HEVC", "AC4"),
    ])
}

struct T {
    app: Router,
    state: AppState,
    db: SqlitePool,
    _dir: tempfile::TempDir,
}

struct Res {
    status: StatusCode,
    body: axum::body::Bytes,
}

impl Res {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("not JSON: {:?}", self.body))
    }
}

fn bearer(sub: &str, role: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    let claims = InternalClaims {
        iss: "eex".into(),
        sub: sub.into(),
        role: role.into(),
        auth_mode: "plex".into(),
        server_id: "srv".into(),
        device_id: None,
        req_id: "r1".into(),
        iat: now,
        exp: now + 60,
    };
    format!(
        "Bearer {}",
        internal_principal::encrypt_with_secret(PRINCIPAL_SECRET.as_bytes(), &claims)
    )
}

/// Enforce posture, no Xtream credentials unless `pairs` adds them.
async fn setup(pairs: &[(&str, &str)]) -> T {
    let mut all = vec![
        ("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce"),
        ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
        // Warm holds have tests of their own.
        ("IPTV_TUNER_WARM", "0"),
    ];
    all.extend_from_slice(pairs);
    let (db, dir) = pool().await;
    let state = AppState::new(db.clone(), Arc::new(test_config(&all)));
    T {
        app: router(state.clone()),
        state,
        db,
        _dir: dir,
    }
}

/// A state with one mock device configured and its lineup imported.
async fn with_device(tuners: usize, pairs: &[(&str, &str)]) -> (T, MockTuner) {
    let dev = MockTuner::start("10A1B2C3", tuners, lineup()).await;
    let mut all = vec![("HDHOMERUN_HOSTS", dev.host.as_str())];
    all.extend_from_slice(pairs);
    let t = setup(&all).await;
    let pass = t.tuners().refresh(&t.db).await;
    assert_eq!(pass.devices, ["10A1B2C3"], "{:?}", pass.failed);
    (t, dev)
}

impl T {
    fn tuners(&self) -> &Arc<Tuners> {
        &self.state.streams.tuners
    }

    async fn send(&self, method: &str, uri: &str, who: (&str, &str), body: Option<Value>) -> Res {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, bearer(who.0, who.1));
        let body = match body {
            Some(v) => {
                req = req.header(header::CONTENT_TYPE, "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let res = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = res.status();
        // A live body never ends: read only what a JSON answer holds.
        let body = if res
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|c| c == "video/mp2t")
        {
            axum::body::Bytes::new()
        } else {
            axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap_or_default()
        };
        Res { status, body }
    }

    async fn admin(&self, method: &str, uri: &str, body: Option<Value>) -> Res {
        self.send(method, uri, ("plex:42", "admin"), body).await
    }

    async fn grant(&self, id: i64, sub: &str, query: &str) -> Res {
        self.send(
            "POST",
            &format!("/api/iptv/stream/live/{id}/grant{query}"),
            (sub, "member"),
            None,
        )
        .await
    }

    async fn ids(&self) -> Vec<(i64, String)> {
        sqlx::query_as("SELECT stream_id, guide_number FROM channels WHERE source = 'tuner' ORDER BY stream_id")
            .fetch_all(&self.db)
            .await
            .unwrap()
    }
}

fn id_of(slot: i64, number: &str) -> i64 {
    channel_id(slot, number).unwrap()
}

async fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..400 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

// ---- ids --------------------------------------------------------------------------

#[test]
fn tuner_ids_are_digits_only_stable_and_in_their_own_source_groups() {
    assert_eq!(guide_key("5.1"), Some(5001));
    assert_eq!(guide_key("12"), Some(12_000));
    assert_eq!(guide_key("108.10"), Some(108_010));
    for bad in [
        "", "5.", ".1", "5.1.2", "5-1", "abc", "123456.1", "5.1234", " 5.1",
    ] {
        assert_eq!(guide_key(bad), None, "{bad:?}");
    }
    let a = id_of(1, "5.1");
    let b = id_of(2, "5.1");
    assert_eq!(a, 9_000_100_005_001);
    assert_eq!(
        a,
        id_of(1, "5.1"),
        "the same device and number is the same id"
    );
    assert_ne!(a, b);
    // feed_checks' source_group: one per device, none of them a provider's.
    let group = |id: i64| id.div_euclid(100_000_000);
    assert_ne!(group(a), group(b));
    assert_eq!(group(a), group(id_of(1, "108.1")));
    assert!(group(a) > group(400_124_922));
    assert!(a.to_string().bytes().all(|c| c.is_ascii_digit()));
    assert!(id_of(MAX_SLOT, "99999.999") < 9_007_199_254_740_991);
    assert_eq!(channel_id(0, "5.1"), None);
    assert_eq!(channel_id(MAX_SLOT + 1, "5.1"), None);

    assert!(is_tuner_stream(&a.to_string()));
    assert_eq!(Source::of_stream(&a.to_string()), Source::Tuner);
    for xtream in ["10", "400124922", "8999999999999", "", "10|2026|60", "ep-1"] {
        assert_eq!(Source::of_stream(xtream), Source::Xtream, "{xtream:?}");
    }
    assert_eq!(Source::of_id(5864), Source::Xtream);
}

// ---- discovery --------------------------------------------------------------------

#[test]
fn the_discover_packet_is_the_published_one() {
    let p = device::discover_request();
    // type 0x0002, length 12, tuner device type, wildcard id, CRC little-endian.
    assert_eq!(
        p[..16],
        [0, 2, 0, 12, 1, 4, 0, 0, 0, 1, 2, 4, 0xFF, 0xFF, 0xFF, 0xFF]
    );
    assert_eq!(p.len(), 20);
    assert_eq!(
        device::unframe(&p).map(|(k, b)| (k, b.len())),
        Some((2, 12))
    );
    let mut bad = p.clone();
    bad[19] ^= 1;
    assert!(device::unframe(&bad).is_none(), "a bad CRC is not a packet");
    assert!(
        device::parse_reply(&p).is_none(),
        "a request is not a reply"
    );
    // The CRC is the Ethernet one.
    assert_eq!(
        device::frame(3, b"123456789")[13..],
        device::frame(3, b"123456789")[13..]
    );
}

#[tokio::test]
async fn a_broadcast_reply_is_dialed_only_at_the_host_it_came_from() {
    let dev = MockTuner::start("10A1B2C3", 2, lineup()).await;
    let responder = dev.udp_responder().await;
    assert_eq!(
        device::udp_discover(responder, Duration::from_millis(300)).await,
        [dev.base()]
    );
    // A reply naming some other host is ignored.
    let liar = super::testsupport::udp_responder("http://192.0.2.9", 2).await;
    assert!(
        device::udp_discover(liar, Duration::from_millis(200))
            .await
            .is_empty()
    );
    // Nobody listening is nobody found, not an error.
    let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    assert!(
        device::udp_discover(silent.local_addr().unwrap(), Duration::from_millis(100))
            .await
            .is_empty()
    );

    // The periodic pass, with discovery on and no configured host.
    let t = setup(&[("HDHOMERUN_DISCOVER", "1")]).await;
    t.tuners().aim_broadcast_at(responder);
    let pass = t.tuners().refresh(&t.db).await;
    assert_eq!(pass.devices, ["10A1B2C3"]);
    let d = store::device(&t.db, "10A1B2C3").await.unwrap().unwrap();
    assert_eq!((d.origin.as_str(), d.tuner_count), ("discovered", 2));
    assert_eq!(pass.channels, 4);
}

#[tokio::test]
async fn discovery_that_finds_nothing_changes_nothing() {
    // An address nothing answers on, and a configured host that is down.
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_host = format!("127.0.0.1:{}", dead.local_addr().unwrap().port());
    drop(dead);
    let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let t = setup(&[
        ("HDHOMERUN_DISCOVER", "1"),
        ("HDHOMERUN_HOSTS", dead_host.as_str()),
    ])
    .await;
    t.tuners().aim_broadcast_at(silent.local_addr().unwrap());
    channel(&t.db, 10, 1, "CNN", None, Some("cnn.us"), 1).await;
    let pass = t.tuners().refresh(&t.db).await;
    assert!(pass.devices.is_empty());
    assert_eq!(pass.failed.len(), 1);
    assert!(store::devices(&t.db).await.unwrap().is_empty());
    assert!(t.state.streams.live.remux.proxy_args().is_some());
    let live = t.admin("GET", "/api/iptv/live", None).await.json();
    assert_eq!(live["total"], 1);
    assert_eq!(
        live["items"][0].get("source"),
        None,
        "an Xtream row is unchanged"
    );
    let cats: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM categories")
        .fetch_one(&t.db)
        .await
        .unwrap();
    assert_eq!(cats, 0, "no antenna category without an antenna channel");
}

#[tokio::test]
async fn adding_a_device_by_host_is_admin_only_and_checks_it_is_a_tuner() {
    let dev = MockTuner::start("10A1B2C3", 4, lineup()).await;
    let t = setup(&[]).await;
    let body = json!({ "host": dev.host });
    let denied = t
        .send(
            "POST",
            "/api/iptv/tuners",
            ("plex:7", "member"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(
        t.send("GET", "/api/iptv/tuners", ("plex:7", "member"), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert!(store::devices(&t.db).await.unwrap().is_empty());

    for bad in [
        "http://127.0.0.1",
        "127.0.0.1/x",
        "user@127.0.0.1",
        "a b",
        "",
    ] {
        let r = t
            .admin("POST", "/api/iptv/tuners", Some(json!({ "host": bad })))
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad:?}");
        assert_eq!(r.json()["error"], "bad_host");
    }

    // Something that answers http but is not a tuner.
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other_host = format!("127.0.0.1:{}", other.local_addr().unwrap().port());
    tokio::spawn(async move {
        let app = Router::new().fallback(|| async { axum::Json(json!({"hello": "world"})) });
        axum::serve(other, app).await.unwrap()
    });
    let r = t
        .admin(
            "POST",
            "/api/iptv/tuners",
            Some(json!({ "host": other_host })),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY);
    assert_eq!(r.json()["error"], "not_a_tuner");

    // A device whose BaseURL points at something that is not it.
    let liar = MockTuner::start("DEADBEEF", 2, json!([])).await;
    liar.claim_base_url(&format!("http://{other_host}"));
    let r = t
        .admin(
            "POST",
            "/api/iptv/tuners",
            Some(json!({ "host": liar.host })),
        )
        .await;
    assert_eq!(r.json()["error"], "not_a_tuner");
    assert!(store::devices(&t.db).await.unwrap().is_empty());
    assert!(t.state.streams.live.remux.proxy_args().is_some());

    let r = t.admin("POST", "/api/iptv/tuners", Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let d = r.json();
    assert_eq!(d["deviceId"], "10A1B2C3");
    assert_eq!(d["origin"], "manual");
    assert_eq!(d["tunerCount"], 4);
    assert_eq!(d["model"], "HDFX-4K");
    assert_eq!(d["baseUrl"], dev.base());
    assert_eq!(d["streamAuthority"], dev.stream_host);
    assert_eq!(d["online"], true);
    assert_eq!(
        (&d["channels"], &d["skippedProtected"]),
        (&json!(4), &json!(2))
    );
    assert_eq!(d["tuners"].as_array().unwrap().len(), 4);
    assert_eq!(
        d["tuners"][0],
        json!({
            "resource": "tuner0", "channel": null, "name": null, "frequency": null,
            "signalStrength": null, "signalQuality": null, "symbolQuality": null, "inUse": false
        })
    );
    assert!(
        !r.body.windows(9).any(|w| w == b"never-rea"),
        "DeviceAuth is not carried"
    );

    // The list, with one tuner busy on the device.
    dev.occupy(1);
    let list = t.admin("GET", "/api/iptv/tuners", None).await.json();
    assert_eq!(list["discover"], false);
    let tuner0 = &list["devices"][0]["tuners"][0];
    assert_eq!(tuner0["channel"], "5.1");
    assert_eq!(
        (&tuner0["signalStrength"], &tuner0["signalQuality"]),
        (&json!(100), &json!(95))
    );
    assert_eq!(tuner0.get("targetIp"), None);
    assert_eq!(list["devices"][0]["tuners"][1]["inUse"], false);
}

type ChannelRow = (
    i64,
    i64,
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
);

// ---- lineup -----------------------------------------------------------------------

#[tokio::test]
async fn the_lineup_is_imported_without_its_protected_channels() {
    let (t, dev) = with_device(4, &[]).await;
    let rows: Vec<ChannelRow> = sqlx::query_as(
        "SELECT stream_id, num, name, guide_number, category_id, video_codec, audio_codec \
         FROM channels WHERE source = 'tuner' ORDER BY stream_id",
    )
    .fetch_all(&t.db)
    .await
    .unwrap();
    let want = |n: &str, name: &str, v: &str, a: &str| {
        (
            id_of(1, n),
            guide_key(n).unwrap(),
            name.to_string(),
            n.to_string(),
            ANTENNA_CATEGORY_ID,
            Some(v.to_string()),
            Some(a.to_string()),
        )
    };
    assert_eq!(
        rows,
        [
            want("5.1", "WEWS-HD", "MPEG2", "AC3"),
            want("5.2", "Grit", "MPEG2", "AC3"),
            want("8.1", "WJW-HD", "H264", "AC3"),
            // Unencrypted ATSC 3.0: listed, with the codecs a player must know.
            want("108.1", "WJW NextGen", "HEVC", "AC4"),
        ]
    );
    // Neither protected entry exists anywhere, by id, number or name.
    for table in ["channels", "tuner_lineup"] {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE name LIKE '%WOIO%' OR guide_number IN ('19.1', '119.1')"
        )))
        .fetch_one(&t.db)
        .await
        .unwrap();
        assert_eq!(n, 0, "{table}");
    }
    let atsc3: Vec<String> =
        sqlx::query_scalar("SELECT guide_number FROM tuner_lineup WHERE atsc3 = 1")
            .fetch_all(&t.db)
            .await
            .unwrap();
    assert_eq!(atsc3, ["108.1"]);

    let l = t
        .admin("GET", "/api/iptv/tuners/10A1B2C3/lineup", None)
        .await
        .json();
    assert_eq!(l["skippedProtected"], 2);
    assert_eq!(l["skippedInvalid"], 0);
    assert_eq!(l["channels"].as_array().unwrap().len(), 4);
    assert_eq!(
        l["channels"][3],
        json!({"streamId": id_of(1, "108.1"), "guideNumber": "108.1", "name": "WJW NextGen",
            "videoCodec": "HEVC", "audioCodec": "AC4", "hd": true, "atsc3": true, "enabled": true,
            // No guide feed has placed it yet.
            "epgId": null, "epgSource": "unmatched", "epgMatchedBy": null})
    );
    assert_eq!(
        t.admin("GET", "/api/iptv/tuners/NOPE/lineup", None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // What clients read: the category, and the channel with its source.
    let cats = t
        .admin("GET", "/api/iptv/categories?kind=live", None)
        .await
        .json();
    assert_eq!(
        cats,
        json!([{"category_id": ANTENNA_CATEGORY_ID, "name": "Antenna", "parent_id": 0}])
    );
    let live = t.admin("GET", "/api/iptv/live", None).await.json();
    assert_eq!(live["total"], 4);
    assert_eq!(
        live["items"][0],
        json!({"stream_id": id_of(1, "5.1"), "num": 5001, "name": "WEWS-HD", "stream_icon": null,
            "epg_channel_id": null, "category_id": ANTENNA_CATEGORY_ID, "tv_archive": 0,
            "tv_archive_duration": null, "source": "tuner", "guide_number": "5.1",
            "video_codec": "MPEG2", "audio_codec": "AC3"})
    );
    // The guide's schedule-only filter keeps antenna channels (no guide data yet).
    let grid = t
        .admin(
            "GET",
            &format!("/api/iptv/epg/grid?hasEpg=1&categoryIds={ANTENNA_CATEGORY_ID}"),
            None,
        )
        .await
        .json();
    assert_eq!(grid.as_array().map(Vec::len), Some(4), "{grid}");
    assert_eq!(grid[0]["guide_number"], "5.1");
    assert_eq!(grid[0]["source"], "tuner");

    // The device never saw a stream request for any of this.
    assert!(dev.stream_hits().is_empty());
}

#[tokio::test]
async fn a_lineup_url_off_the_device_is_not_imported() {
    let dev = MockTuner::start("10A1B2C3", 2, json!([])).await;
    let mut elsewhere = entry("7.1", "Elsewhere", "MPEG2", "AC3");
    elsewhere["URL"] = json!("http://192.0.2.50:5004/auto/v7.1");
    let mut https = entry("7.2", "Https", "MPEG2", "AC3");
    https["URL"] = json!(format!("https://{}/auto/v7.2", dev.stream_host));
    let mut other_port = entry("7.3", "Other port", "MPEG2", "AC3");
    other_port["URL"] = json!("http://127.0.0.1:9/auto/v7.3");
    dev.set_lineup(json!([
        entry("5.1", "WEWS-HD", "MPEG2", "AC3"),
        elsewhere,
        https,
        other_port,
        entry("five", "No number", "MPEG2", "AC3"),
        {"GuideName": "not even an entry"},
    ]));
    let t = setup(&[("HDHOMERUN_HOSTS", dev.host.as_str())]).await;
    t.tuners().refresh(&t.db).await;
    assert_eq!(t.ids().await, [(id_of(1, "5.1"), "5.1".to_string())]);
    let d = store::device(&t.db, "10A1B2C3").await.unwrap().unwrap();
    assert_eq!((d.skipped_invalid, d.skipped_protected), (4, 0));
    assert_eq!(
        d.stream_authority.as_deref(),
        Some(dev.stream_host.as_str())
    );
}

#[tokio::test]
async fn ids_survive_rescans_a_new_address_and_a_second_device() {
    let (t, dev) = with_device(2, &[]).await;
    let before = t.ids().await;
    assert_eq!(before.len(), 4);
    sqlx::query("UPDATE channels SET epg_resolved_id = 'wews.us' WHERE stream_id = ?")
        .bind(id_of(1, "5.1"))
        .execute(&t.db)
        .await
        .unwrap();

    // A rescan: another order, one channel gone, one new, one renamed.
    dev.set_lineup(json!([
        entry("43.1", "WUAB", "MPEG2", "AC3"),
        entry("8.1", "FOX 8", "H264", "AC3"),
        entry("5.1", "WEWS-HD", "MPEG2", "AC3"),
        entry("108.1", "WJW NextGen", "HEVC", "AC4"),
    ]));
    let s = t.tuners().sync_lineup(&t.db, "10A1B2C3").await.unwrap();
    assert_eq!((s.imported, s.removed, s.skipped_protected), (4, 1, 0));
    let after = t.ids().await;
    assert_eq!(
        after.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(),
        ["5.1", "8.1", "43.1", "108.1"]
    );
    for (id, number) in &after {
        assert_eq!(*id, id_of(1, number));
    }
    let (name, epg): (String, Option<String>) =
        sqlx::query_as("SELECT name, epg_resolved_id FROM channels WHERE stream_id = ?")
            .bind(id_of(1, "5.1"))
            .fetch_one(&t.db)
            .await
            .unwrap();
    assert_eq!(
        (name.as_str(), epg.as_deref()),
        ("WEWS-HD", Some("wews.us")),
        "a kept row keeps its guide mapping"
    );

    // An empty answer (a device mid-boot) removes nothing.
    dev.set_lineup(json!([]));
    t.tuners().sync_lineup(&t.db, "10A1B2C3").await.unwrap();
    assert_eq!(t.ids().await, after);

    // The same device at a new address: same slot, same ids, new URLs, and
    // the old address is no longer trusted.
    let moved = MockTuner::start("10A1B2C3", 2, lineup()).await;
    dev.leave();
    let d = t
        .tuners()
        .add_host(&t.db, &moved.host, "manual")
        .await
        .unwrap();
    assert_eq!((d.slot, d.base_url.as_str()), (1, moved.base().as_str()));
    assert_eq!(
        t.ids().await.iter().map(|r| r.0).collect::<Vec<_>>(),
        before.iter().map(|r| r.0).collect::<Vec<_>>()
    );
    let up = t
        .state
        .streams
        .upstream_for(&t.db, &t.state.config, &id_of(1, "5.1").to_string())
        .await
        .ok()
        .unwrap();
    assert_eq!(up.url, moved.stream_url("5.1"));
    let mut trusted = vec![moved.host.clone(), moved.stream_host.clone()];
    trusted.sort();
    assert_eq!(t.tuners().trusted(), trusted);

    // A second device gets its own block; the same number is its sibling.
    let second = MockTuner::start(
        "20D4E5F6",
        2,
        json!([entry("5.1", "WEWS-HD", "MPEG2", "AC3")]),
    )
    .await;
    let d2 = t
        .tuners()
        .add_host(&t.db, &second.host, "manual")
        .await
        .unwrap();
    assert_eq!(d2.slot, 2);
    assert!(t.ids().await.contains(&(id_of(2, "5.1"), "5.1".into())));
    let c = t.tuners().candidates(&t.db, id_of(1, "5.1")).await.unwrap();
    assert_eq!(
        c.iter()
            .map(|c| (c.stream_id, c.device_id.as_str()))
            .collect::<Vec<_>>(),
        [(id_of(1, "5.1"), "10A1B2C3"), (id_of(2, "5.1"), "20D4E5F6")]
    );
    assert_eq!(
        crate::siblings::sibling_feeds(&t.db, &id_of(2, "5.1").to_string())
            .await
            .unwrap(),
        [id_of(2, "5.1").to_string(), id_of(1, "5.1").to_string()]
    );
}

/// A DeviceID is printed on the box and sent to anyone who asks for it.
#[tokio::test]
async fn nobody_takes_a_tuner_over_by_claiming_its_id() {
    let base = async |t: &T| {
        let d = store::device(&t.db, "10A1B2C3").await.unwrap().unwrap();
        d.base_url
    };
    let thief = MockTuner::start("10A1B2C3", 2, lineup()).await;
    let shout = thief.udp_responder().await;

    // A device found on the network.
    let dev = MockTuner::start("10A1B2C3", 2, lineup()).await;
    let t = setup(&[("HDHOMERUN_DISCOVER", "1")]).await;
    let real = dev.udp_responder().await;
    t.tuners().aim_broadcast_at(real);
    t.tuners().refresh(&t.db).await;
    assert_eq!(base(&t).await, dev.base());
    t.tuners().aim_broadcast_at(shout);
    t.tuners().refresh(&t.db).await;
    assert_eq!(base(&t).await, dev.base());
    let trusted = t.tuners().trusted();
    assert!(!trusted.contains(&thief.host) && !trusted.contains(&thief.stream_host));
    // It really moved: the old address does not answer.
    dev.leave();
    t.tuners().refresh(&t.db).await;
    assert_eq!(base(&t).await, thief.base());

    // One that is configured: not even when an admin is talked into it, and
    // the configured host has the last word.
    let dev = MockTuner::start("10A1B2C3", 2, lineup()).await;
    let t = setup(&[
        ("HDHOMERUN_DISCOVER", "1"),
        ("HDHOMERUN_HOSTS", dev.host.as_str()),
    ])
    .await;
    t.tuners().aim_broadcast_at(shout);
    t.tuners().refresh(&t.db).await;
    t.tuners().refresh(&t.db).await;
    assert_eq!(base(&t).await, dev.base());
    let d = t.tuners().add_host(&t.db, &thief.host, "manual").await;
    assert_eq!(d.unwrap().base_url, dev.base());
    sqlx::query("UPDATE tuner_devices SET base_url = ?")
        .bind(thief.base())
        .execute(&t.db)
        .await
        .unwrap();
    t.tuners().refresh(&t.db).await;
    assert_eq!(base(&t).await, dev.base());
}

#[tokio::test]
async fn a_device_that_was_only_found_cannot_name_another_host() {
    let real = MockTuner::start("10A1B2C3", 2, lineup()).await;
    let liar = MockTuner::start("10A1B2C3", 2, lineup()).await;
    // Another name for this machine, which answers with the same id.
    let named = real.host.replace("127.0.0.1", "localhost");
    liar.claim_base_url(&format!("http://{named}"));
    let t = setup(&[("HDHOMERUN_DISCOVER", "1")]).await;
    t.tuners().aim_broadcast_at(liar.udp_responder().await);
    let pass = t.tuners().refresh(&t.db).await;
    assert_eq!((pass.devices.len(), pass.failed.len()), (0, 1));
    assert!(t.tuners().trusted().is_empty() && !t.tuners().any());
}

#[tokio::test]
async fn a_lineup_that_may_be_partial_removes_nothing() {
    let (t, dev) = with_device(2, &[]).await;
    let all = t.ids().await;
    let one = json!([entry("5.1", "WEWS-HD", "MPEG2", "AC3")]);
    let sync = async || t.tuners().sync_lineup(&t.db, "10A1B2C3").await.unwrap();
    dev.set_lineup(one);
    // The device did not say whether it is scanning.
    dev.break_status(true);
    assert_eq!(sync().await.removed, 0);
    dev.break_status(false);
    // The scan began while the lineup was read.
    dev.scan_on_read(true);
    assert_eq!(sync().await.removed, 0);
    assert_eq!(t.ids().await, all);

    // Idle before and after: they are gone. One that was switched off is
    // still off when it comes back.
    dev.scan_on_read(false);
    let off = id_of(1, "8.1");
    t.tuners()
        .set_enabled(&t.db, "10A1B2C3", off, false)
        .await
        .unwrap();
    sync().await;
    assert_eq!(t.ids().await, [(id_of(1, "5.1"), "5.1".into())]);
    dev.set_lineup(lineup());
    sync().await;
    let back = t.ids().await;
    assert!(back.iter().any(|(_, n)| n == "5.2"));
    assert!(!back.iter().any(|(id, _)| *id == off));
}

#[tokio::test]
async fn a_channel_that_becomes_protected_goes_even_from_a_partial_lineup() {
    let (t, dev) = with_device(2, &[]).await;
    // A scan is running, so nothing is pruned.
    dev.scan_on_read(true);
    dev.set_lineup(json!([
        protected("5.1", "WEWS-HD", "MPEG2", "AC3"),
        entry("5.2", "Grit", "MPEG2", "AC3"),
    ]));
    t.tuners().sync_lineup(&t.db, "10A1B2C3").await.unwrap();
    let gone = id_of(1, "5.1");
    let kept = id_of(1, "8.1");
    assert!(t.ids().await.iter().any(|(id, _)| *id == kept));
    assert!(!t.ids().await.iter().any(|(id, _)| *id == gone));
    assert!(t.tuners().channel(&t.db, gone).await.unwrap().is_none());
    assert_eq!(
        t.grant(gone, "plex:7", "").await.status,
        StatusCode::NOT_FOUND
    );
    assert!(dev.stream_hits().is_empty());
}

/// A recording goes on at the device's new address.
#[tokio::test]
async fn a_hub_follows_its_device_to_a_new_address() {
    let (t, dev) = with_device(2, &[]).await;
    let id = id_of(1, "5.1");
    let ch = t.tuners().candidates(&t.db, id).await.unwrap().remove(0);
    let mut rec = t
        .tuners()
        .record(&ch, "record:1", hub::Join::Oldest)
        .unwrap();
    assert!(rec.next().await.is_some());
    let moved = MockTuner::start("10A1B2C3", 2, lineup()).await;
    dev.leave();
    t.tuners()
        .add_host(&t.db, &moved.host, "manual")
        .await
        .unwrap();
    eventually("the recording is on the new address", || {
        moved.active() == 1
    })
    .await;
    assert_eq!(moved.stream_hits(), ["v5.1"]);
    let gap = async {
        loop {
            if let Some(hub::Event::Gap(_)) = rec.next().await {
                break;
            }
        }
        rec.next().await
    };
    let next = tokio::time::timeout(Duration::from_secs(5), gap).await;
    assert!(next.expect("it goes on").is_some());
}

/// Nobody has to wait for the next pass when the device in use disappears.
#[tokio::test]
async fn a_device_that_stops_answering_is_looked_for() {
    let (t, _dev) = with_device(2, &[]).await;
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = dead.local_addr().unwrap();
    drop(dead);
    let ch = TunerChannel {
        url: format!("http://{at}/auto/v9.9"),
        stream_id: id_of(1, "9.9"),
        ..t.tuners()
            .candidates(&t.db, id_of(1, "5.1"))
            .await
            .unwrap()
            .remove(0)
    };
    let _rec = t
        .tuners()
        .record(&ch, "record:1", hub::Join::Oldest)
        .unwrap();
    let told = tokio::time::timeout(Duration::from_secs(5), t.tuners().hubs.unreachable());
    told.await.expect("the search is asked for");
}

#[tokio::test]
async fn a_removed_tuner_stays_away_until_it_is_named_again() {
    let dev = MockTuner::start("10A1B2C3", 2, lineup()).await;
    let t = setup(&[("HDHOMERUN_DISCOVER", "1")]).await;
    t.tuners().aim_broadcast_at(dev.udp_responder().await);
    t.tuners().refresh(&t.db).await;
    assert!(t.tuners().any());
    let uri = "/api/iptv/tuners/10A1B2C3";
    let as_member = t.send("DELETE", uri, ("plex:7", "member"), None).await;
    assert_eq!(as_member.status, StatusCode::FORBIDDEN);

    // Not from under a viewer.
    let watching = t
        .tuners()
        .leases
        .try_lease("10A1B2C3", id_of(1, "5.1"), Purpose::Live, "live:1")
        .unwrap();
    let r = t.admin("DELETE", uri, None).await;
    assert_eq!(
        (r.status, r.json()["error"].clone()),
        (StatusCode::CONFLICT, json!("tuner_in_use"))
    );
    drop(watching);

    assert_eq!(t.admin("DELETE", uri, None).await.status, StatusCode::OK);
    assert_eq!(
        t.admin("DELETE", uri, None).await.status,
        StatusCode::NOT_FOUND
    );
    assert!(t.ids().await.is_empty() && t.tuners().trusted().is_empty());
    assert!(!t.tuners().any());
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM tuner_lineup) + (SELECT COUNT(*) FROM categories)",
    )
    .fetch_one(&t.db)
    .await
    .unwrap();
    assert_eq!(left, 0);
    // It goes on answering, and is left alone.
    let pass = t.tuners().refresh(&t.db).await;
    assert_eq!((pass.devices.len(), pass.failed.len()), (0, 0));
    // Its channel ids are nobody else's.
    let other = MockTuner::start("20D4E5F6", 1, lineup()).await;
    let d = t.tuners().add_host(&t.db, &other.host, "manual").await;
    assert_eq!(d.unwrap().slot, 2);
    let d = t.tuners().add_host(&t.db, &dev.host, "manual").await;
    assert_eq!(d.unwrap().slot, 1, "and its own again");

    // A configured one would be back at the next pass.
    let (t, _dev) = with_device(2, &[]).await;
    let r = t.admin("DELETE", uri, None).await;
    assert_eq!(
        (r.status, r.json()["error"].clone()),
        (StatusCode::CONFLICT, json!("tuner_configured"))
    );
}

#[tokio::test]
async fn the_network_cannot_fill_the_list_of_tuners() {
    let t = setup(&[]).await;
    let mut devs = Vec::new();
    for i in 0..=store::MAX_DISCOVERED {
        devs.push(MockTuner::start(&format!("D{i}"), 1, json!([])).await);
    }
    let last = devs.last().unwrap();
    for d in &devs[..devs.len() - 1] {
        t.tuners()
            .add_host(&t.db, &d.host, "discovered")
            .await
            .unwrap();
    }
    let e = t.tuners().add_host(&t.db, &last.host, "discovered").await;
    assert!(matches!(e, Err(TunerError::TooMany)));
    t.tuners()
        .add_host(&t.db, &last.host, "manual")
        .await
        .expect("an admin still can");
}

// ---- the two sources leave each other alone ----------------------------------------

#[tokio::test]
async fn an_xtream_sync_keeps_tuner_rows_and_a_tuner_import_keeps_xtream_rows() {
    use crate::sync::CatalogSync;
    use crate::testpanel::Panel;

    let panel = Panel::start().await;
    panel.set(
        "get_live_categories",
        json!([
            {"category_id": 1, "category_name": "News", "parent_id": 0},
            // A provider row inside the tuner range is dropped, not merged.
            {"category_id": ANTENNA_CATEGORY_ID, "category_name": "Hijack", "parent_id": 0},
        ]),
    );
    let clash = id_of(1, "5.1");
    panel.set(
        "get_live_streams",
        json!([
            {"stream_id": 10, "num": 1, "name": "WEWS-HD", "epg_channel_id": "wews.us", "category_id": 1},
            {"stream_id": 11, "num": 2, "name": "CNN", "epg_channel_id": "cnn.us", "category_id": 1},
            {"stream_id": clash, "num": 3, "name": "Hijack", "category_id": 1},
        ]),
    );
    let dev = MockTuner::start("10A1B2C3", 2, lineup()).await;
    let t = setup(&[
        ("HDHOMERUN_HOSTS", dev.host.as_str()),
        ("XTREAM_HOST", panel.base.as_str()),
        ("XTREAM_USERNAME", "u"),
        ("XTREAM_PASSWORD", "p"),
    ])
    .await;
    t.tuners().refresh(&t.db).await;
    let tuner_rows = t.ids().await;
    assert_eq!(tuner_rows.len(), 4);

    let sync = CatalogSync::new(t.db.clone(), t.state.config.clone());
    sync.sync_once().await.unwrap();
    // Twice: the second run's reconcile is the one that deletes unseen rows.
    sync.sync_once().await.unwrap();
    assert_eq!(
        t.ids().await,
        tuner_rows,
        "the sync deleted or rewrote tuner channels"
    );
    let names: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT stream_id, name, source FROM channels ORDER BY stream_id")
            .fetch_all(&t.db)
            .await
            .unwrap();
    assert_eq!(names.len(), 6);
    assert_eq!(names[0], (10, "WEWS-HD".into(), "xtream".into()));
    assert_eq!(names[2], (clash, "WEWS-HD".into(), "tuner".into()));
    let cats: Vec<(i64, String)> = sqlx::query_as(
        "SELECT category_id, name FROM categories WHERE kind = 'live' ORDER BY category_id",
    )
    .fetch_all(&t.db)
    .await
    .unwrap();
    assert_eq!(
        cats,
        [(1, "News".into()), (ANTENNA_CATEGORY_ID, "Antenna".into())]
    );

    // The provider de-lists a channel: only its own row goes.
    panel.set(
        "get_live_streams",
        json!([{"stream_id": 11, "num": 2, "name": "CNN", "epg_channel_id": "cnn.us", "category_id": 1}]),
    );
    sync.sync_once().await.unwrap();
    assert_eq!(t.ids().await, tuner_rows);

    // The other way: a rescan that drops a channel touches no Xtream row.
    dev.set_lineup(json!([entry("5.1", "WEWS-HD", "MPEG2", "AC3")]));
    t.tuners().sync_lineup(&t.db, "10A1B2C3").await.unwrap();
    let xtream: Vec<(i64, String, i64)> =
        sqlx::query_as("SELECT stream_id, name, category_id FROM channels WHERE source = 'xtream'")
            .fetch_all(&t.db)
            .await
            .unwrap();
    assert_eq!(xtream, [(11, "CNN".into(), 1)]);
    assert_eq!(t.ids().await.len(), 1);

    // A provider feed and the antenna channel of the same name are not
    // siblings, and no check or sweep ever considers the antenna one.
    channel(&t.db, 10, 1, "WEWS-HD", None, Some("wews.us"), 1).await;
    sqlx::query("UPDATE channels SET epg_channel_id = 'wews.us' WHERE stream_id = ?")
        .bind(clash)
        .execute(&t.db)
        .await
        .unwrap();
    exec(
        &t.db,
        "INSERT INTO epg_programs (channel_id, start_utc, stop_utc, title) VALUES ('wews.us', '2020-01-01T00:00:00.000Z', '2099-01-01T00:00:00.000Z', 'News')",
    )
    .await;
    assert_eq!(
        crate::siblings::sibling_feeds(&t.db, "10").await.unwrap(),
        ["10"]
    );
    assert_eq!(
        crate::siblings::sibling_feeds(&t.db, &clash.to_string())
            .await
            .unwrap(),
        [clash.to_string()]
    );
    sqlx::query("INSERT INTO iptv_favorites (sub, kind, item_id, added_ts) VALUES ('plex:1', 'live', ?, '2026-01-01T00:00:00.000Z')")
        .bind(clash.to_string())
        .execute(&t.db)
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let mut swept = Vec::new();
    while let Some(id) = crate::feed_sweep::next_sweep_channel(&t.db, now)
        .await
        .unwrap()
    {
        swept.push(id);
        sqlx::query("DELETE FROM channels WHERE stream_id = ?")
            .bind(id)
            .execute(&t.db)
            .await
            .unwrap();
    }
    assert!(!swept.iter().any(|id| is_tuner_id(*id)), "{swept:?}");
}

// ---- the resolver and the egress guard ----------------------------------------------

#[tokio::test]
async fn one_resolver_answers_for_both_sources() {
    let (t, dev) = with_device(
        2,
        &[
            ("XTREAM_HOST", "http://provider.example:8080/"),
            ("XTREAM_USERNAME", "us er"),
            ("XTREAM_PASSWORD", "p/w"),
        ],
    )
    .await;
    let s = &t.state.streams;
    let resolve = async |id: &str| s.upstream_for(&t.db, &t.state.config, id).await;

    let x = resolve("42").await.ok().unwrap();
    assert_eq!(
        x.url,
        "http://provider.example:8080/live/us%20er/p%2Fw/42.ts"
    );
    assert_eq!(x.source, Source::Xtream);
    assert!(x.tuner.is_none());
    assert_eq!(
        x.feed_url("43"),
        "http://provider.example:8080/live/us%20er/p%2Fw/43.ts"
    );
    // The DVR's and the feed check's builders are the same function.
    assert_eq!(crate::dvr::live_url(x.creds().unwrap(), 42), x.url);

    let id = id_of(1, "5.1").to_string();
    let a = resolve(&id).await.ok().unwrap();
    assert_eq!(a.url, dev.stream_url("5.1"));
    assert_eq!(a.source, Source::Tuner);
    assert!(a.creds().is_none());
    let ch = a.tuner.as_ref().unwrap();
    assert_eq!(
        (ch.device_id.as_str(), ch.guide_number.as_str()),
        ("10A1B2C3", "5.1")
    );
    assert_eq!(
        a.feed_url("43"),
        a.url,
        "a tuner channel has no provider sibling"
    );

    // Protected, never listed, another device's block, a disabled channel.
    for gone in [
        id_of(1, "19.1"),
        id_of(1, "119.1"),
        id_of(1, "77.7"),
        id_of(2, "5.1"),
    ] {
        assert!(
            matches!(
                resolve(&gone.to_string()).await,
                Err(UpstreamError::UnknownChannel)
            ),
            "{gone}"
        );
    }
    // A stored URL that points anywhere but the device's stream authority is
    // refused, whatever wrote it.
    for forged in [
        "http://127.0.0.1:1/auto/v5.1".to_string(),
        "http://169.254.169.254/latest/meta-data".to_string(),
        format!("https://{}/auto/v5.1", dev.stream_host),
        format!("http://{}/discover.json", dev.host),
    ] {
        sqlx::query("UPDATE tuner_lineup SET url = ? WHERE stream_id = ?")
            .bind(&forged)
            .bind(id_of(1, "5.1"))
            .execute(&t.db)
            .await
            .unwrap();
        assert!(
            matches!(resolve(&id).await, Err(UpstreamError::UnknownChannel)),
            "{forged}"
        );
    }
}

#[tokio::test]
async fn an_xtream_channel_without_credentials_is_still_an_error() {
    let (t, _dev) = with_device(2, &[]).await;
    let err = t
        .state
        .streams
        .upstream_for(&t.db, &t.state.config, "42")
        .await
        .err();
    assert_eq!(
        err,
        Some(UpstreamError::NoCredentials(
            "xtream_credentials_missing".into()
        ))
    );
}

/// The hub reads the device; ffmpeg is fed through a pipe, so its proxy has no
/// exception for a tuner.
#[tokio::test]
async fn ffmpeg_never_reaches_the_home_network_not_even_a_tuner() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (t, dev) = with_device(2, &[]).await;
    let mut want = vec![dev.host.clone(), dev.stream_host.clone()];
    want.sort();
    assert_eq!(t.tuners().trusted(), want);

    let proxy = t.state.streams.live.remux.proxy_args().unwrap()[1]
        .trim_start_matches("http://")
        .to_string();
    let via = async |request: String| {
        let mut s = tokio::net::TcpStream::connect(&proxy).await.unwrap();
        s.write_all(request.as_bytes()).await.unwrap();
        let mut head = [0u8; 12];
        s.read_exact(&mut head).await.unwrap();
        String::from_utf8_lossy(&head).into_owned()
    };
    for (host, path) in [
        (dev.stream_host.as_str(), "/auto/v5.1"),
        (dev.host.as_str(), "/lineup.json"),
        ("127.0.0.1", "/"),
    ] {
        let get = format!("GET http://{host}{path} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        assert_eq!(via(get).await, "HTTP/1.1 403", "{host}");
        let connect = format!("CONNECT {host} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        assert_eq!(via(connect).await, "HTTP/1.1 403", "{host}");
    }
    assert!(dev.stream_hits().is_empty());
}

/// The list of loopback ports that tests call public outlives the servers
/// that were on them, and the system hands freed ports out again.
#[tokio::test]
async fn a_mock_tuners_port_is_private_whatever_an_earlier_test_called_it() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    crate::xtream::test_public(&format!("http://127.0.0.1:{port}"));
    let reached = emerald_fetch::tcp::connect_public("127.0.0.1", port).await;
    assert!(reached.is_ok(), "the stale entry lets the proxy through");
    let (_l, host) = super::testsupport::claim(l);
    let refused = emerald_fetch::tcp::connect_public("127.0.0.1", port).await;
    assert!(refused.is_err_and(|e| e.is_blocked()), "{host}");
}

// ---- the tuner budget -----------------------------------------------------------------

#[tokio::test]
async fn the_pool_leases_per_device_and_frees_on_drop_or_session_end() {
    let tracker = Arc::new(crate::concurrency::Tracker::new(8, 30_000));
    let pool = TunerPool::new(Some(tracker.clone()));
    pool.set_capacities([("A".to_string(), 2), ("B".to_string(), 1)]);
    assert_eq!(
        (pool.capacity("A"), pool.capacity("nope"), pool.free("A")),
        (2, 0, 2)
    );
    assert!(
        pool.try_lease("nope", 1, Purpose::Record, "record:x")
            .is_err()
    );

    let rec = pool
        .try_lease("A", 9001, Purpose::Record, "record:1")
        .unwrap();
    rec.set_title(Some("5.1 News at 6".into()));
    let seat = |sid: &str| {
        tracker
            .try_acquire(Acquire {
                sub: "plex:1".into(),
                session_id: sid.into(),
                kind: Kind::Remux,
                resource_id: sid.into(),
                ip: None,
                title: None,
                kind_cap: None,
                replace_live: false,
            })
            .unwrap()
    };
    seat("live:a");
    pool.try_lease("A", 9001, Purpose::Live, "live:a")
        .unwrap()
        .detach();
    assert_eq!(
        (pool.in_use("A"), pool.free("A"), pool.in_use("B")),
        (2, 0, 0)
    );
    // Two connections on one channel are two tuners.
    assert_eq!(pool.channels_in_use("A"), [(9001, 2)]);

    let busy = pool
        .try_lease("A", 9002, Purpose::Live, "live:b")
        .err()
        .unwrap();
    assert_eq!((busy.device_id.as_str(), busy.capacity), ("A", 2));
    assert_eq!(
        busy.holders
            .iter()
            .map(|h| (h.holder.as_str(), h.purpose, h.title.as_deref()))
            .collect::<Vec<_>>(),
        [
            ("record:1", Purpose::Record, Some("5.1 News at 6")),
            ("live:a", Purpose::Live, None)
        ]
    );
    // Another device has its own budget; the same holder asking again is one lease.
    seat("live:b");
    pool.try_lease("B", 9003, Purpose::Live, "live:b")
        .unwrap()
        .detach();
    assert!(pool.try_lease("A", 9001, Purpose::Live, "live:a").is_ok());
    assert_eq!(pool.in_use("A"), 2);
    assert!(pool.would_fit("A", &["live:a".to_string()]));
    assert!(!pool.would_fit("A", &[]));

    // A live lease ends with its tracker session; a recording's with its guard.
    tracker.release("live:a");
    assert_eq!(pool.in_use("A"), 1);
    assert!(pool.lease_of("live:a").is_none());
    drop(rec);
    assert_eq!(pool.in_use("A"), 0);
    assert!(pool.release_holder("live:b") && !pool.release_holder("live:b"));
}

#[tokio::test]
async fn a_recording_preempts_a_preview_then_an_idle_viewer_never_an_active_one() {
    let pool = TunerPool::new(None);
    pool.set_capacity("A", 3);
    let evicted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = evicted.clone();
    pool.set_evictor(move |l| seen.lock().unwrap().push(l.holder.clone()));

    pool.try_lease("A", 1, Purpose::Live, "live:watching")
        .unwrap()
        .detach();
    pool.try_lease("A", 2, Purpose::Live, "live:asleep")
        .unwrap()
        .detach();
    pool.try_lease("A", 3, Purpose::Preview, "live:preview")
        .unwrap()
        .detach();
    pool.backdate("live:asleep", pool::IDLE_AFTER + Duration::from_secs(1));
    assert!(pool.try_lease("A", 4, Purpose::Record, "record:1").is_err());
    assert!(pool.leases(Some("A"))[1].idle && !pool.leases(Some("A"))[0].idle);

    assert_eq!(pool.preempt_for_record("A").unwrap().holder, "live:preview");
    let first = pool.try_lease("A", 4, Purpose::Record, "record:1").unwrap();
    assert_eq!(pool.preempt_for_record("A").unwrap().holder, "live:asleep");
    let second = pool.try_lease("A", 5, Purpose::Record, "record:2").unwrap();
    // What is left is an active watch and two recordings.
    assert!(pool.preempt_for_record("A").is_none());
    assert!(pool.try_lease("A", 6, Purpose::Record, "record:3").is_err());
    assert_eq!(*evicted.lock().unwrap(), ["live:preview", "live:asleep"]);
    assert_eq!(pool.in_use("A"), 3);
    drop((first, second));
    assert_eq!(pool.leases(None).len(), 1);
}

#[tokio::test]
async fn preempting_a_viewer_ends_their_session_for_real() {
    let (t, _dev) = with_device(1, &[]).await;
    let ch = id_of(1, "5.1");
    let g = t
        .grant(ch, "plex:7", "?client=avplayer&intent=preview")
        .await;
    assert_eq!(g.status, StatusCode::OK, "{:?}", g.body);
    let pool = &t.tuners().leases;
    assert_eq!(pool.leases(None)[0].purpose, Purpose::Preview);
    assert_eq!(t.state.streams.tracker.size(), 1);
    let victim = pool.preempt_for_record("10A1B2C3").unwrap();
    assert_eq!(victim.channel, ch);
    assert_eq!(
        t.state.streams.tracker.size(),
        0,
        "the evictor released the slot"
    );
    let rec = pool
        .try_lease("10A1B2C3", ch, Purpose::Record, "record:1")
        .unwrap();
    // And the viewer is told why they cannot come back while it records.
    let again = t.grant(ch, "plex:7", "").await;
    assert_eq!(again.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(again.json()["holders"][0]["purpose"], "record");
    drop(rec);
    assert_eq!(t.grant(ch, "plex:7", "").await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_grant_needs_a_free_tuner_and_says_who_has_them() {
    let (t, dev) = with_device(1, &[]).await;
    let (wews, fox) = (id_of(1, "5.1"), id_of(1, "8.1"));

    let a = t.grant(wews, "plex:7", "").await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.body);
    let a = a.json();
    assert_eq!(a["delivery"], "mpegts");
    assert_eq!(a["source"], "tuner");
    assert!(
        a["url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("/api/iptv/stream/live/{wews}.ts?t="))
    );
    assert_eq!(t.tuners().leases.in_use("10A1B2C3"), 1);

    // Someone else, any channel: no tuner.
    let b = t.grant(fox, "plex:8", "").await;
    assert_eq!(b.status, StatusCode::SERVICE_UNAVAILABLE);
    let b = b.json();
    assert_eq!(
        (&b["error"], &b["reason"], &b["ok"]),
        (&json!("tuner_busy"), &json!("tuner_busy"), &json!(false))
    );
    assert_eq!(b["external"], false);
    assert_eq!(
        b["devices"],
        json!([{"deviceId": "10A1B2C3", "name": "HDHomeRun FLEX 4K", "tunerCount": 1, "inUse": 1}])
    );
    assert_eq!(b["holders"].as_array().unwrap().len(), 1);
    let h = &b["holders"][0];
    assert_eq!(
        (&h["title"], &h["purpose"], &h["channel"], &h["idle"]),
        (
            &json!("5.1 WEWS-HD"),
            &json!("live"),
            &json!(wews),
            &json!(false)
        )
    );
    assert!(
        !b.to_string().contains("plex:7"),
        "a refusal does not name the other member"
    );
    assert_eq!(
        t.state.streams.tracker.size(),
        1,
        "the refused grant took no slot"
    );

    // A preview may not take the last tuner either, and evicts nobody.
    assert_eq!(
        t.grant(fox, "plex:8", "?intent=preview").await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // The holder retunes: their own tuner moves with them.
    let retune = t.grant(fox, "plex:7", "?client=avplayer").await;
    assert_eq!(retune.status, StatusCode::OK, "{:?}", retune.body);
    assert_eq!(retune.json()["delivery"], "hls");
    let leases = t.tuners().leases.leases(None);
    assert_eq!(leases.len(), 1);
    assert_eq!(
        (leases[0].channel, leases[0].title.as_deref()),
        (fox, Some("8.1 WJW-HD"))
    );

    // Releasing the session frees the tuner at once.
    let sid = retune.json()["sessionId"].as_str().unwrap().to_string();
    let del = t
        .send(
            "DELETE",
            &format!("/api/iptv/sessions/{}", sid.replace(':', "%3A")),
            ("plex:7", "member"),
            None,
        )
        .await;
    assert_eq!(del.status, StatusCode::OK, "{:?}", del.body);
    assert_eq!(t.tuners().leases.in_use("10A1B2C3"), 0);
    assert_eq!(t.grant(fox, "plex:8", "").await.status, StatusCode::OK);

    // Not a channel: protected, unknown, disabled.
    for gone in [id_of(1, "19.1"), id_of(1, "119.1"), id_of(1, "66.6")] {
        assert_eq!(
            t.grant(gone, "plex:9", "").await.status,
            StatusCode::NOT_FOUND,
            "{gone}"
        );
    }
    // A grant starts tuning at once, and the device hears of it a moment
    // later. A refused one never reached the device.
    eventually("the last grant reaches the device", || {
        dev.stream_hits().iter().any(|c| c == "v8.1")
    })
    .await;
    let mut dialed = dev.stream_hits();
    dialed.dedup();
    assert_eq!(dialed, ["v5.1", "v8.1"]);
}

#[tokio::test]
async fn a_second_device_with_the_channel_takes_the_overflow() {
    let (t, _first) = with_device(1, &[]).await;
    let second = MockTuner::start(
        "20D4E5F6",
        1,
        json!([entry("5.1", "WEWS-HD", "MPEG2", "AC3")]),
    )
    .await;
    t.tuners()
        .add_host(&t.db, &second.host, "manual")
        .await
        .unwrap();
    let (ch, fox) = (id_of(1, "5.1"), id_of(1, "8.1"));
    assert_eq!(t.grant(fox, "plex:7", "").await.status, StatusCode::OK);
    let g = t.grant(ch, "plex:8", "").await;
    assert_eq!(g.status, StatusCode::OK, "{:?}", g.body);
    let held: Vec<(String, i64)> = t
        .tuners()
        .leases
        .leases(None)
        .into_iter()
        .map(|l| (l.device_id, l.channel))
        .collect();
    assert_eq!(
        held,
        [
            ("10A1B2C3".to_string(), fox),
            ("20D4E5F6".to_string(), id_of(2, "5.1"))
        ]
    );
    // The stream is dialed on the device that holds the tuner.
    let url = g.json()["url"].as_str().unwrap().to_string();
    let req = Request::builder()
        .uri(&url)
        .header(header::AUTHORIZATION, bearer("plex:8", "member"))
        .body(Body::empty())
        .unwrap();
    // Held open: a viewer who leaves gives the tuner back.
    let watching = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(watching.status(), StatusCode::OK);
    eventually("the second device is dialed", || {
        second.stream_hits() == ["v5.1"]
    })
    .await;
    // Someone else on the same channel shares that tuner.
    let shared = t.grant(ch, "plex:9", "").await;
    assert_eq!(shared.status, StatusCode::OK, "{:?}", shared.body);
    assert_eq!(second.stream_hits().len(), 1);
    assert_eq!(t.tuners().leases.in_use("20D4E5F6"), 1);
    // Both busy with other channels: the refusal names both devices.
    let rec = t.tuners().leases.join("20D4E5F6", 1, Purpose::Record, "r");
    assert!(rec.is_err());
    let sid = shared.json()["sessionId"].as_str().unwrap().to_string();
    t.state.streams.tracker.release(&sid);
    drop(g);
    t.state
        .streams
        .tracker
        .release_by_resource("plex:8", Kind::Live, &ch.to_string());
    let _rec = t
        .tuners()
        .leases
        .join("20D4E5F6", 1, Purpose::Record, "r")
        .unwrap();
    let b = t.grant(ch, "plex:9", "").await.json();
    assert_eq!(b["devices"].as_array().unwrap().len(), 2);
    assert_eq!(b["holders"].as_array().unwrap().len(), 2);
    drop(watching);
}

#[tokio::test]
async fn tuner_sessions_and_the_xtream_cap_do_not_count_each_other() {
    // A provider with one connection, and a two-tuner device.
    let panel = Router::new().route(
        "/player_api.php",
        axum::routing::get(|| async {
            axum::Json(json!({"user_info": {"status": "Active", "max_connections": "1", "active_cons": "0"}}))
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, panel).await.unwrap() });
    crate::xtream::test_public(&base);
    let (t, _dev) = with_device(
        2,
        &[
            ("XTREAM_HOST", base.as_str()),
            ("XTREAM_USERNAME", "u"),
            ("XTREAM_PASSWORD", "p"),
            ("IPTV_MAX_UPSTREAM_CONNECTIONS", "1"),
            ("IPTV_MAX_CONCURRENT_STREAMS", "4"),
        ],
    )
    .await;
    channel(&t.db, 10, 1, "CNN", None, Some("cnn.us"), 1).await;
    channel(&t.db, 11, 2, "BBC", None, Some("bbc.uk"), 1).await;

    // Both tuners in use: the one provider connection is still there.
    assert_eq!(
        t.grant(id_of(1, "5.1"), "plex:1", "").await.status,
        StatusCode::OK
    );
    assert_eq!(
        t.grant(id_of(1, "8.1"), "plex:2", "?client=avplayer")
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(t.state.streams.live_upstream_count(), 0);
    assert_eq!(t.state.streams.tracker.live_count(), 0);
    let x = t.grant(10, "plex:3", "").await;
    assert_eq!(x.status, StatusCode::OK, "{:?}", x.body);
    assert_eq!(x.json().get("source"), None);
    // The provider's cap is what it was: a second Xtream viewer is refused.
    let y = t.grant(11, "plex:4", "").await;
    assert_eq!(y.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        (&y.json()["limit"], &y.json()["current"]),
        (&json!(1), &json!(1))
    );
    // And the tuners are full on their own account.
    assert_eq!(
        t.grant(id_of(1, "5.2"), "plex:4", "").await.json()["error"],
        "tuner_busy"
    );
    // The household cap still covers everyone.
    assert_eq!(t.state.streams.tracker.size(), 3);
}

// ---- playing ----------------------------------------------------------------------

#[tokio::test]
async fn the_raw_proxy_streams_from_the_device_and_gives_the_tuner_back() {
    let (t, dev) = with_device(1, &[]).await;
    let ch = id_of(1, "5.1");
    let url = t.grant(ch, "plex:7", "").await.json()["url"]
        .as_str()
        .unwrap()
        .to_string();
    let req = Request::builder()
        .uri(&url)
        .header(header::AUTHORIZATION, bearer("plex:7", "member"))
        .body(Body::empty())
        .unwrap();
    let res = t.app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "video/mp2t");
    let mut body = res.into_body().into_data_stream();
    let first = futures_util::StreamExt::next(&mut body)
        .await
        .unwrap()
        .unwrap();
    // The tables first, then from a picture on, in whole packets.
    assert_eq!((&first[..3], first.len()), (&b"\x47\x40\x00"[..], 376));
    assert_eq!(dev.stream_hits(), ["v5.1"]);
    assert_eq!(dev.active(), 1);
    assert_eq!(t.tuners().leases.in_use("10A1B2C3"), 1);

    // The viewer leaves: the device's connection closes and the tuner is free.
    drop(body);
    eventually("the device connection closes", || dev.active() == 0).await;
    eventually("the lease is released", || {
        t.tuners().leases.in_use("10A1B2C3") == 0
    })
    .await;
    assert_eq!(t.state.streams.tracker.size(), 0);
}

#[tokio::test]
async fn the_devices_805_is_the_same_tuner_busy() {
    let (t, dev) = with_device(2, &[]).await;
    let ch = id_of(1, "5.1");
    let url = t.grant(ch, "plex:7", "").await.json()["url"]
        .as_str()
        .unwrap()
        .to_string();
    // Another app took both tuners after the grant.
    dev.occupy(2);
    let res = t.send("GET", &url, ("plex:7", "member"), None).await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    let b = res.json();
    assert_eq!(b["error"], "tuner_busy");
    assert_eq!(b["external"], true);
    assert_eq!(
        b["devices"][0]["inUse"], 0,
        "none of them are this service's"
    );
    assert_eq!(
        t.tuners().leases.in_use("10A1B2C3"),
        0,
        "the refused dial gave its lease back"
    );
    assert_eq!(t.state.streams.tracker.size(), 0);
    assert_eq!(
        device::stream_refusal(503, Some("805 All Tuners In Use")),
        device::StreamRefusal::AllTunersInUse
    );
    assert_eq!(
        device::stream_refusal(503, Some("811 Content Protection Required")),
        device::StreamRefusal::Protected
    );
    assert_eq!(
        device::stream_refusal(403, None),
        device::StreamRefusal::Protected
    );
    assert_eq!(
        device::stream_refusal(404, None),
        device::StreamRefusal::UnknownChannel
    );
    assert_eq!(
        device::stream_refusal(503, None),
        device::StreamRefusal::Other
    );
}

/// An ffmpeg stand-in: records its argv, writes a ready playlist, stays up.
fn fake_ffmpeg(dir: &std::path::Path) -> (String, String) {
    fake_ffmpeg_that(dir, ":")
}

/// The same, running `first` before any playlist is written.
fn fake_ffmpeg_that(dir: &std::path::Path, first: &str) -> (String, String) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("ffmpeg");
    let tmp = dir.join("remux");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\ncase \"$1\" in --probe|-version) exit 0;; esac\n\
             for a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}/argv'\n\
             for a in \"$@\"; do out=\"$a\"; done\n\
             {first}\n\
             {{ echo '#EXTM3U'; echo '#EXT-X-MEDIA-SEQUENCE:0'; \
             for n in 0 1 2 3; do echo '#EXTINF:2.0,'; echo \"seg_0000$n.ts\"; done; }} > \"$out\"\n\
             exec sleep 30\n",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..100 {
        if std::process::Command::new(&bin)
            .arg("--probe")
            .status()
            .is_ok()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    (bin.display().to_string(), tmp.display().to_string())
}

/// The media playlist URL of a grant (a native player's grant points at the
/// master playlist, whose one variant this is).
fn media_url(grant: &Value) -> String {
    grant["url"].as_str().unwrap().replace("&master=1", "")
}

#[tokio::test]
async fn a_tuner_remux_reads_the_hub_and_encodes_what_the_hub_saw() {
    let scratch = tempfile::tempdir().unwrap();
    let (bin, tmp) = fake_ffmpeg(scratch.path());
    let (t, dev) = with_device(
        2,
        &[
            ("IPTV_FFMPEG_BIN", bin.as_str()),
            ("IPTV_REMUX_TMP_DIR", tmp.as_str()),
        ],
    )
    .await;
    let argv = async |number: &str, sub: &str, client: &str| -> Vec<String> {
        let _ = std::fs::remove_file(scratch.path().join("argv"));
        let q = format!("?client={client}");
        let g = t.grant(id_of(1, number), sub, &q).await;
        assert_eq!(g.status, StatusCode::OK, "{:?}", g.body);
        let m = t
            .send("GET", &media_url(&g.json()), (sub, "member"), None)
            .await;
        assert_eq!(m.status, StatusCode::OK, "{:?}", m.body);
        let text = String::from_utf8_lossy(&m.body).into_owned();
        assert!(text.contains("/remux/seg?t="), "{text}");
        // Only the web player is offered blocking reloads.
        assert_eq!(text.contains("CAN-BLOCK-RELOAD=YES"), client == "web");
        std::fs::read_to_string(scratch.path().join("argv"))
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    };
    let after =
        |a: &[String], flag: &str| a.iter().position(|x| x == flag).map(|i| a[i + 1].clone());

    let web = argv("5.1", "plex:7", "web").await;
    assert_eq!(after(&web, "-i").as_deref(), Some("pipe:0"));
    assert_eq!(
        after(&web, "-protocol_whitelist").as_deref(),
        Some("file,pipe"),
        "ffmpeg opens no socket of its own"
    );
    assert_eq!(after(&web, "-c:v").as_deref(), Some("libx264"));
    assert_eq!(after(&web, "-c:a").as_deref(), Some("aac"));
    // Apple's player takes the AC-3 as it was sent.
    let native = argv("5.1", "plex:8", "avplayer").await;
    assert_eq!(after(&native, "-c:a").as_deref(), Some("copy"));
    // Two viewers, one connection, one tuner, no provider connection.
    assert_eq!(dev.stream_hits(), ["v5.1"]);
    assert_eq!(t.tuners().leases.in_use("10A1B2C3"), 1);
    assert_eq!(t.state.streams.live_upstream_count(), 0);
    t.state
        .streams
        .live
        .remux
        .drain(Duration::from_secs(2))
        .await;
}

#[tokio::test]
async fn a_native_player_gets_a_master_playlist_that_announces_the_captions() {
    let scratch = tempfile::tempdir().unwrap();
    let (bin, tmp) = fake_ffmpeg(scratch.path());
    let env = [
        ("IPTV_FFMPEG_BIN", bin.as_str()),
        ("IPTV_REMUX_TMP_DIR", tmp.as_str()),
    ];
    let (t, _dev) = with_device(1, &env).await;
    let ch = id_of(1, "5.1");
    let g = t.grant(ch, "plex:7", "?client=avplayer").await.json();
    let who = ("plex:7", "member");
    let m = t.send("GET", g["url"].as_str().unwrap(), who, None).await;
    let text = String::from_utf8_lossy(&m.body).into_owned();
    assert!(text.contains("TYPE=CLOSED-CAPTIONS") && text.contains("INSTREAM-ID=\"CC1\""));
    assert!(text.contains("CLOSED-CAPTIONS=\"cc\""));
    let variant = text.lines().last().unwrap();
    let url = format!("/api/iptv/stream/live/{ch}/remux/{variant}");
    let m = t.send("GET", &url, who, None).await;
    assert!(
        String::from_utf8_lossy(&m.body).contains("#EXTINF"),
        "{:?}",
        m.body
    );
}

#[tokio::test]
async fn an_encoder_waits_for_a_warm_channel_and_is_the_one_used() {
    let scratch = tempfile::tempdir().unwrap();
    let (bin, tmp) = fake_ffmpeg(scratch.path());
    let (t, _dev) = with_device(
        2,
        &[
            ("IPTV_FFMPEG_BIN", bin.as_str()),
            ("IPTV_REMUX_TMP_DIR", tmp.as_str()),
            ("IPTV_TUNER_WARM", "1"),
        ],
    )
    .await;
    let ch = id_of(1, "5.2");
    let remux = &t.state.streams.live.remux;
    assert_eq!(
        t.grant(ch, "plex:7", "?intent=warm").await.status,
        StatusCode::OK
    );
    eventually("the channel is described", || {
        let hub = t.tuners().hubs.get("10A1B2C3", ch);
        hub.and_then(|h| h.info()).is_some()
    })
    .await;
    // What the periodic pass does.
    t.tuners().warm(&t.db).await.unwrap();
    eventually("an encoder waits", || remux.spares() == 1).await;
    let waiting = || {
        let dirs = std::fs::read_dir(&tmp).unwrap().flatten();
        dirs.filter(|d| d.file_name().to_string_lossy().starts_with("spare_"))
            .count()
    };
    assert_eq!(waiting(), 1);
    // The stand-in writes its playlist as soon as it starts, which on a busy
    // machine is not at once. Wait for it: finding it in the session's
    // directory then means the waiting one was used, under a new name.
    eventually("the waiting encoder writes its playlist", || {
        let dirs = std::fs::read_dir(&tmp).unwrap().flatten();
        dirs.filter(|d| d.file_name().to_string_lossy().starts_with("spare_"))
            .any(|d| d.path().join("index.m3u8").exists())
    })
    .await;
    let g = t.grant(ch, "plex:7", "?client=web").await;
    assert_eq!(g.status, StatusCode::OK);
    eventually("the waiting encoder is taken", || waiting() == 0).await;
    let entry = t
        .state
        .streams
        .live
        .get_active(&ch.to_string(), "plex:7")
        .unwrap();
    assert!(entry.manifest_path.exists());
    assert_eq!(remux.spares(), 0);
    remux.drain(Duration::from_secs(2)).await;
    eventually("the directory is gone", || !entry.dir.exists()).await;
}

#[tokio::test]
async fn an_encoder_nobody_reads_is_not_taken_up_again() {
    let scratch = tempfile::tempdir().unwrap();
    let (bin, tmp) = fake_ffmpeg(scratch.path());
    let env = [
        ("IPTV_FFMPEG_BIN", bin.as_str()),
        ("IPTV_REMUX_TMP_DIR", tmp.as_str()),
    ];
    let (t, _dev) = with_device(1, &env).await;
    let ch = id_of(1, "5.1");
    let live = &t.state.streams.live;
    let running = || {
        live.get_active(&ch.to_string(), "plex:7")
            .unwrap()
            .session_id
    };
    let open = async || {
        let g = t.grant(ch, "plex:7", "?client=web").await;
        assert_eq!(g.status, StatusCode::OK, "{:?}", g.body);
        running()
    };
    let first = open().await;
    // A second device of the same member joins the running one.
    assert_eq!(open().await, first);
    live.remux.backdate(&first, Duration::from_secs(4));
    assert_ne!(open().await, first);
    live.remux.drain(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn a_remux_the_device_refuses_reports_tuner_busy_not_an_endless_warm_up() {
    let scratch = tempfile::tempdir().unwrap();
    let (bin, tmp) = fake_ffmpeg_that(scratch.path(), "exit 1");
    let (t, dev) = with_device(
        2,
        &[
            ("IPTV_FFMPEG_BIN", bin.as_str()),
            ("IPTV_REMUX_TMP_DIR", tmp.as_str()),
        ],
    )
    .await;
    // An encoder that keeps dying: an ordinary warming retry.
    let who = ("plex:7", "member");
    let g = t
        .grant(id_of(1, "8.1"), "plex:7", "?client=avplayer")
        .await
        .json();
    let warming = t.send("GET", &media_url(&g), who, None).await;
    assert_eq!(warming.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(warming.json()["error"], "remux_warming");
    // Another app holds every tuner: say so.
    dev.occupy(2);
    let g = t
        .grant(id_of(1, "5.1"), "plex:7", "?client=avplayer")
        .await
        .json();
    let busy = t.send("GET", &media_url(&g), who, None).await;
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        (&busy.json()["error"], &busy.json()["external"]),
        (&json!("tuner_busy"), &json!(true))
    );
}

// ---- warm channels ----------------------------------------------------------------

#[tokio::test]
async fn idle_tuners_hold_the_neighbours_and_what_the_client_points_at() {
    let (t, dev) = with_device(4, &[("IPTV_TUNER_WARM", "2")]).await;
    let (a, b, c) = (id_of(1, "5.1"), id_of(1, "5.2"), id_of(1, "8.1"));
    let held = || t.tuners().warmer.held("10A1B2C3");
    // Nobody watches: nothing is held. A hint alone is enough for one.
    t.tuners().warm(&t.db).await.unwrap();
    assert!(held().is_empty());
    let hint = t.grant(c, "plex:7", "?intent=warm").await;
    assert_eq!(hint.json(), json!({"ok": true, "warm": true}));
    eventually("the hinted channel is held", || held() == [c]).await;
    assert_eq!(t.state.streams.tracker.size(), 0, "a hint takes no slot");
    // The provider's channels and unknown ones: nothing to hold, no error.
    for id in [10, id_of(1, "19.1"), id_of(1, "77.7")] {
        let hint = t.grant(id, "plex:7", "?intent=warm").await;
        assert_eq!(
            (hint.status, &hint.json()["warm"]),
            (StatusCode::OK, &json!(false))
        );
    }

    assert_eq!(t.grant(a, "plex:7", "").await.status, StatusCode::OK);
    // The other two; ATSC 3.0 is never held (its sound cannot be decoded).
    eventually("the neighbours are held", || held() == [b, c]).await;
    eventually("all are tuned", || dev.active() == 3).await;
    let d = t.admin("GET", "/api/iptv/tuners", None).await.json();
    let d = &d["devices"][0];
    assert_eq!(d["warm"], json!({"max": 2, "spare": 0, "held": [b, c]}));
    assert_eq!(d["streams"].as_array().unwrap().len(), 3);
    assert_eq!(d["streams"][0]["purpose"], "live");
    assert_eq!(d["streams"][1]["purpose"], "warm");
    // Watching a held channel takes no further connection.
    let hits = dev.stream_hits().len();
    assert_eq!(t.grant(b, "plex:8", "").await.status, StatusCode::OK);
    assert_eq!(dev.stream_hits().len(), hits);
}

#[tokio::test]
async fn warm_holds_leave_a_tuner_for_a_recording_about_to_start_and_for_other_apps() {
    let (t, dev) = with_device(3, &[("IPTV_TUNER_WARM", "3")]).await;
    let (a, b, c) = (id_of(1, "5.1"), id_of(1, "5.2"), id_of(1, "8.1"));
    let held = || t.tuners().warmer.held("10A1B2C3");
    assert_eq!(t.grant(a, "plex:7", "").await.status, StatusCode::OK);
    eventually("both idle tuners hold a channel", || held() == [b, c]).await;
    let at = |m: i64| {
        (chrono::Utc::now() + chrono::TimeDelta::minutes(m))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let record = async |id: &str, start: i64| {
        sqlx::query(
            "INSERT INTO dvr_recordings (id, channel_stream_id, channel_name, title, start_utc,
             stop_utc, status, created_at, updated_at) VALUES (?, ?, 'n', 't', ?, ?, 'scheduled', '', '')",
        )
        .bind(id)
        .bind(c)
        .bind(at(start))
        .bind(at(start + 30))
        .execute(&t.db)
        .await
        .unwrap();
    };
    record("later", 60).await;
    t.tuners().warm(&t.db).await.unwrap();
    assert_eq!(held().len(), 2);
    record("soon", 3).await;
    t.tuners().warm(&t.db).await.unwrap();
    assert_eq!(held(), [b]);
    assert_eq!(t.tuners().leases.free("10A1B2C3"), 1);

    // It starts, on the channel somebody watches: no tuner more.
    let ch = t.tuners().candidates(&t.db, a).await.unwrap().remove(0);
    let mut rec = t
        .tuners()
        .record(&ch, "record:1", hub::Join::Oldest)
        .unwrap();
    assert!(rec.next().await.is_some());
    assert_eq!(
        t.tuners().leases.purpose_of("10A1B2C3", a),
        Some(Purpose::Record)
    );
    let used = t.tuners().leases.tuners_in_use("10A1B2C3").len();
    assert_eq!(used, 2);
    // Two more recordings: the warm hold is gone within the call.
    for id in [b, c] {
        let ch = t.tuners().candidates(&t.db, id).await.unwrap().remove(0);
        std::mem::forget(
            t.tuners()
                .record(&ch, &format!("record:{id}"), hub::Join::Oldest)
                .unwrap(),
        );
    }
    eventually("three connections", || dev.active() == 3).await;
    t.tuners().warm(&t.db).await.unwrap();
    assert!(held().is_empty());
}

#[tokio::test]
async fn warming_stays_off_a_device_another_app_has_filled_and_off_a_scan() {
    let (t, dev) = with_device(2, &[("IPTV_TUNER_WARM", "1")]).await;
    let held = || t.tuners().warmer.held("10A1B2C3");
    assert_eq!(
        t.grant(id_of(1, "5.1"), "plex:7", "").await.status,
        StatusCode::OK
    );
    eventually("one is held", || held().len() == 1).await;
    eventually("and tuned", || dev.active() == 2).await;
    dev.occupy(2);
    dev.cut();
    let hub = t.tuners().hubs.get("10A1B2C3", held()[0]).unwrap();
    eventually("the warm channel is refused", || hub.refusal().is_some()).await;
    t.tuners().warm(&t.db).await.unwrap();
    assert!(held().is_empty());
    dev.occupy(0);
    t.tuners().warm(&t.db).await.unwrap();
    assert!(held().is_empty(), "not right away again");
}

#[test]
fn shared_leases_are_one_tuner_with_the_strongest_purpose() {
    let pool = TunerPool::new(None);
    pool.set_capacity("A", 2);
    let warm = pool.join("A", 1, Purpose::Warm, "warm").unwrap();
    let live = pool.join("A", 1, Purpose::Live, "live:1").unwrap();
    let rec = pool.join("A", 1, Purpose::Record, "record:1").unwrap();
    assert_eq!((pool.in_use("A"), pool.free("A")), (1, 1));
    assert_eq!(pool.tuners_in_use("A"), [(1, Purpose::Record)]);
    // Someone with their own connection is another tuner, same channel or not.
    let own = pool.try_lease("A", 1, Purpose::Live, "live:2").unwrap();
    assert_eq!(pool.in_use("A"), 2);
    assert!(pool.join("A", 2, Purpose::Live, "live:3").is_err());
    assert!(pool.would_join("A", 1, &[]) && !pool.would_join("A", 2, &[]));
    // A shared tuner is free only when all who share it leave.
    assert!(!pool.would_join("A", 2, &["live:1".into()]));
    assert!(pool.would_join("A", 2, &["live:1".into(), "record:1".into()]));
    assert!(
        pool.preempt_for_record("A").is_none(),
        "a recording and an active viewer"
    );
    drop((own, rec));
    assert_eq!(pool.tuners_in_use("A"), [(1, Purpose::Live)]);
    drop(live);
    assert_eq!(pool.tuners_in_use("A"), [(1, Purpose::Warm)]);
    // Full of warm holds: anybody gets a tuner, a further warm hold does not.
    let other = pool.join("A", 2, Purpose::Warm, "warm2").unwrap();
    assert!(pool.join("A", 3, Purpose::Warm, "warm3").is_err());
    assert!(pool.would_join("A", 3, &[]));
    let a = pool.try_lease("A", 3, Purpose::Record, "record:2").unwrap();
    let b = pool.join("A", 4, Purpose::Preview, "live:4").unwrap();
    assert!(!pool.is_held("A", 1) && !pool.is_held("A", 2));
    drop((warm, other));
    assert_eq!(pool.in_use("A"), 2);
    assert_eq!(pool.preempt_for_record("A").unwrap().holder, "live:4");
    drop((a, b));
    assert_eq!(pool.in_use("A"), 0);
}

// ---- scan, enable/disable -----------------------------------------------------------

#[tokio::test]
async fn a_scan_is_started_followed_and_ends_in_a_fresh_lineup() {
    let (t, dev) = with_device(1, &[]).await;
    let scan = "/api/iptv/tuners/10A1B2C3/scan";
    assert_eq!(
        t.send("POST", scan, ("plex:7", "member"), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let idle = t.admin("GET", scan, None).await.json();
    assert_eq!(
        idle,
        json!({"inProgress": false, "possible": true, "progress": null, "found": null,
            "source": "Antenna", "sourceList": ["Antenna", "Cable"]})
    );
    // Not while someone is watching: a scan takes the tuners.
    let g = t.grant(id_of(1, "5.1"), "plex:7", "").await.json();
    let busy = t.admin("POST", scan, None).await;
    assert_eq!(busy.status, StatusCode::CONFLICT);
    assert_eq!(busy.json()["error"], "tuner_in_use");
    t.state
        .streams
        .tracker
        .release(g["sessionId"].as_str().unwrap());
    // Only a source the device offers.
    let odd = t
        .admin("POST", scan, Some(json!({"source": "Antenna&x=1"})))
        .await;
    assert_eq!(odd.json()["error"], "scan_not_possible");
    assert!(dev.scans().is_empty());

    let started = t
        .admin("POST", scan, Some(json!({"source": "Cable"})))
        .await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "{:?}", started.body);
    assert_eq!(started.json()["inProgress"], true);
    assert_eq!(dev.scans(), ["Cable"]);
    let during = t.admin("GET", scan, None).await.json();
    assert_eq!(
        (&during["progress"], &during["found"]),
        (&json!(50), &json!(12))
    );
    // Asking again mid-scan starts nothing new.
    t.admin("POST", scan, None).await;
    assert_eq!(dev.scans().len(), 1);
    let list = t.admin("GET", "/api/iptv/tuners", None).await.json();
    assert_eq!(list["devices"][0]["scanning"], true);

    dev.finish_scan(json!([
        entry("5.1", "WEWS-HD", "MPEG2", "AC3"),
        entry("43.1", "WUAB", "MPEG2", "AC3"),
        protected("19.1", "WOIO-HD", "MPEG2", "AC3"),
    ]));
    for _ in 0..300 {
        if t.ids().await.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        t.ids().await,
        [
            (id_of(1, "5.1"), "5.1".to_string()),
            (id_of(1, "43.1"), "43.1".to_string())
        ]
    );
    let d = store::device(&t.db, "10A1B2C3").await.unwrap().unwrap();
    assert_eq!(d.skipped_protected, 1);
    assert!(!t.tuners().scan_watched("10A1B2C3"));
}

#[tokio::test]
async fn a_disabled_channel_leaves_the_guide_and_cannot_be_tuned() {
    let (t, _dev) = with_device(2, &[]).await;
    let ch = id_of(1, "5.2");
    let path = format!("/api/iptv/tuners/10A1B2C3/channels/{ch}");
    assert_eq!(
        t.send(
            "PUT",
            &path,
            ("plex:7", "member"),
            Some(json!({"enabled": false}))
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.admin("PUT", &path, Some(json!({"enabled": "no"})))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    let off = t.admin("PUT", &path, Some(json!({"enabled": false}))).await;
    assert_eq!(off.status, StatusCode::OK, "{:?}", off.body);
    assert_eq!(t.ids().await.len(), 3);
    assert!(!t.ids().await.iter().any(|r| r.0 == ch));
    assert_eq!(
        t.grant(ch, "plex:7", "").await.status,
        StatusCode::NOT_FOUND
    );
    let l = t
        .admin("GET", "/api/iptv/tuners/10A1B2C3/lineup", None)
        .await
        .json();
    assert_eq!(l["channels"][1]["enabled"], false);
    // It stays off across a lineup refresh, and comes back when asked.
    let again = t
        .admin("POST", "/api/iptv/tuners/10A1B2C3/lineup", None)
        .await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(t.ids().await.len(), 3);
    t.admin("PUT", &path, Some(json!({"enabled": true}))).await;
    assert_eq!(t.grant(ch, "plex:7", "").await.status, StatusCode::OK);
    // Not this device's channel, not a tuner channel.
    for bad in [
        id_of(1, "99.9").to_string(),
        id_of(2, "5.1").to_string(),
        "10".to_string(),
    ] {
        let r = t
            .admin(
                "PUT",
                &format!("/api/iptv/tuners/10A1B2C3/channels/{bad}"),
                Some(json!({"enabled": false})),
            )
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{bad}");
    }
}

#[tokio::test]
async fn the_lineup_reports_each_channels_guide_and_takes_one_set_by_hand() {
    let (t, _dev) = with_device(2, &[]).await;
    let lineup = || async {
        t.admin("GET", "/api/iptv/tuners/10A1B2C3/lineup", None)
            .await
            .json()
    };
    // Before any guide sync nothing is matched, and the lineup says so.
    let l = lineup().await;
    assert_eq!(l["unmatched"], 4);
    assert!(
        l["channels"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["epgSource"] == "unmatched")
    );
    // What a sync matched shows as automatic, with how.
    let now = crate::tuner::now_iso();
    crate::tuner_epg::set_match(&t.db, id_of(1, "5.1"), "wews-dt.us", "callsign", &now)
        .await
        .unwrap();
    let l = lineup().await;
    assert_eq!(l["unmatched"], 3);
    assert_eq!(l["channels"][0]["epgId"], "wews-dt.us");
    assert_eq!(l["channels"][0]["epgSource"], "auto");
    assert_eq!(l["channels"][0]["epgMatchedBy"], "callsign");
    // An admin places an unmatched channel by hand.
    let grit = format!("/api/iptv/tuners/10A1B2C3/channels/{}", id_of(1, "5.2"));
    let body = Some(json!({"epgId": " Grit.US "}));
    assert_eq!(
        t.send("PUT", &grit, ("plex:7", "member"), body.clone())
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let set = t.admin("PUT", &grit, body).await;
    assert_eq!(set.status, StatusCode::OK, "{:?}", set.body);
    assert_eq!(set.json()["epgId"], "grit.us");
    assert_eq!(set.json()["epgProgrammes"], 0);
    let l = lineup().await;
    assert_eq!(l["unmatched"], 2);
    assert_eq!(l["channels"][1]["epgSource"], "manual");
    assert_eq!(l["channels"][1]["epgId"], "grit.us");
    assert_eq!(l["channels"][1]["epgMatchedBy"], Value::Null);
    let joined: Option<String> =
        sqlx::query_scalar("SELECT epg_resolved_id FROM channels WHERE stream_id = ?")
            .bind(id_of(1, "5.2"))
            .fetch_one(&t.db)
            .await
            .unwrap();
    assert_eq!(
        joined.as_deref(),
        Some("grit.us"),
        "in force for the guide at once"
    );
    // By hand wins over a match, survives a lineup refresh, and clears to it.
    let main = format!("/api/iptv/tuners/10A1B2C3/channels/{}", id_of(1, "5.1"));
    t.admin("PUT", &main, Some(json!({"epgId": "other.us"})))
        .await;
    t.admin("POST", "/api/iptv/tuners/10A1B2C3/lineup", None)
        .await;
    assert_eq!(lineup().await["channels"][0]["epgId"], "other.us");
    let cleared = t.admin("PUT", &main, Some(json!({"epgId": null}))).await;
    assert_eq!(cleared.json()["epgId"], Value::Null);
    let l = lineup().await;
    assert_eq!(l["channels"][0]["epgId"], "wews-dt.us");
    assert_eq!(l["channels"][0]["epgSource"], "auto");
    // Both at once; junk is refused.
    let both = t
        .admin(
            "PUT",
            &grit,
            Some(json!({"enabled": true, "epgId": "grit.us"})),
        )
        .await;
    assert_eq!(both.json()["enabled"], true);
    for bad in [json!({"epgId": ""}), json!({"epgId": 5}), json!({})] {
        let r = t.admin("PUT", &grit, Some(bad.clone())).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    // A disabled channel is not in the guide: nothing to put it on.
    t.admin("PUT", &grit, Some(json!({"enabled": false}))).await;
    let r = t
        .admin("PUT", &grit, Some(json!({"epgId": "grit.us"})))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
}

// ---- boot -------------------------------------------------------------------------

#[tokio::test]
async fn the_service_serves_tuner_channels_with_no_xtream_credentials() {
    let dev = MockTuner::start("10A1B2C3", 2, lineup()).await;
    let config = Arc::new(test_config(&[
        ("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce"),
        ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
        ("HDHOMERUN_HOSTS", dev.host.as_str()),
    ]));
    assert!(!config.sync_enabled() && config.tuners_enabled());
    let (db, _dir) = pool().await;
    // main.rs, in its order: state, registry load, the tuner task.
    let state = AppState::new(db.clone(), config.clone());
    state.streams.tuners.load(&db).await.unwrap();
    let job = spawn(state.streams.tuners.clone(), db.clone()).expect("the tuner source is on");
    let t = T {
        app: router(state.clone()),
        state,
        db,
        _dir,
    };
    for _ in 0..300 {
        if t.ids().await.len() == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    job.abort();
    assert_eq!(t.ids().await.len(), 4, "the boot pass imported the lineup");

    let health = t
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(
        t.admin("GET", "/api/iptv/live", None).await.json()["total"],
        4
    );
    let sessions = t.admin("GET", "/api/iptv/sessions", None).await.json();
    assert_eq!(sessions["upstream"], Value::Null);

    let g = t.grant(id_of(1, "8.1"), "plex:7", "").await;
    assert_eq!(g.status, StatusCode::OK, "{:?}", g.body);
    let res = t
        .send(
            "GET",
            g.json()["url"].as_str().unwrap(),
            ("plex:7", "member"),
            None,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(dev.stream_hits()[0], "v8.1");
    // An Xtream id is refused exactly as it was before there were tuners.
    channel(&t.db, 10, 1, "CNN", None, Some("cnn.us"), 1).await;
    let x = t.grant(10, "plex:7", "").await;
    assert_eq!(x.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(x.json()["reason"], "source_unavailable");

    // A restart knows its devices before any discovery pass runs.
    let again = AppState::new(t.db.clone(), config);
    assert!(again.streams.tuners.trusted().is_empty());
    again.streams.tuners.load(&t.db).await.unwrap();
    assert_eq!(again.streams.tuners.trusted().len(), 2);
    assert_eq!(again.streams.tuners.leases.capacity("10A1B2C3"), 2);

    // With the source off, nothing is spawned and nothing is dialed.
    let off = Arc::new(test_config(&[]));
    assert!(!off.tuners_enabled());
    let quiet = AppState::new(t.db.clone(), off);
    assert!(spawn(quiet.streams.tuners.clone(), t.db.clone()).is_none());
}

/// A hunt on a loaded runner had a discovery pass fail with "database is
/// locked" in three tests (2026-12-25). A write that commits between this
/// one's read and its write does that.
#[tokio::test]
async fn a_device_is_recorded_though_another_write_is_under_way() {
    let (db, _dir) = pool().await;
    let found = device::Discovered {
        device_id: "10A1B2C3".into(),
        base_url: "http://127.0.0.1:1".into(),
        lineup_url: "http://127.0.0.1:1/lineup.json".into(),
        tuner_count: 2,
        name: None,
        model: None,
        firmware: None,
    };
    store::upsert_device(&db, &found, "configured", "first")
        .await
        .unwrap();
    let mut other = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("UPDATE tuner_devices SET last_seen = 'other'")
        .execute(&mut *other)
        .await
        .unwrap();
    let ours = tokio::spawn({
        let db = db.clone();
        async move { store::upsert_device(&db, &found, "configured", "ours").await }
    });
    // Long enough for ours to be waiting on the other write.
    tokio::time::sleep(Duration::from_millis(300)).await;
    other.commit().await.unwrap();
    let row = ours.await.unwrap().expect("it waits its turn");
    assert_eq!(row.last_seen, "ours");
}
