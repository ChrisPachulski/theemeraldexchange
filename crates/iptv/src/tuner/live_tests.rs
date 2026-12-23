//! Tuner channels end to end over real sockets: the real router, hub and pool
//! against `softtuner`. With `--features requires-ffmpeg`, the real encoder too.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use emerald_contracts::internal_principal::{self, InternalClaims};
use serde_json::Value;
use softtuner::{Channel, Handle, Tuner};

use super::*;
use crate::api::{AppState, router};
use crate::config::test_config;

const PRINCIPAL_SECRET: &str = "pppppppppppppppppppppppppppppppppppppppp";

pub(super) struct App {
    pub state: AppState,
    pub tuner: Handle,
    pub base: String,
    http: reqwest::Client,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

pub(super) struct Grant {
    pub url: String,
    pub session: String,
}

impl App {
    pub async fn start(cfg: softtuner::Config, env: &[(&str, &str)]) -> App {
        let tuner = Tuner::start(softtuner::Config {
            discovery_port: None,
            ..cfg
        })
        .await
        .unwrap();
        let host = tuner.http_base().trim_start_matches("http://").to_string();
        let (db, dir) = crate::catalog::tests::pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let mut all = vec![
            ("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce"),
            ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
            ("HDHOMERUN_HOSTS", host.as_str()),
            ("IPTV_REMUX_TMP_DIR", tmp.path().to_str().unwrap()),
        ];
        all.extend_from_slice(env);
        let state = AppState::new(db, Arc::new(test_config(&all)));
        let pass = state.streams.tuners.refresh(&state.pool).await;
        assert_eq!(pass.devices.len(), 1, "{:?}", pass.failed);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(state.clone());
        // As main.rs does.
        let l = axum::serve::ListenerExt::tap_io(l, |s| {
            let _ = s.set_nodelay(true);
        });
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        App {
            state,
            tuner,
            base,
            http: reqwest::Client::new(),
            _dirs: (dir, tmp),
        }
    }

    pub fn tuners(&self) -> &Arc<Tuners> {
        &self.state.streams.tuners
    }

    pub fn id(&self, number: &str) -> i64 {
        channel_id(1, number).unwrap()
    }

    pub fn device(&self) -> String {
        format!("{:08X}", self.tuner.config().device_id_u32().unwrap())
    }

    pub async fn send(&self, method: &str, path: &str, sub: &str) -> reqwest::Response {
        let now = chrono::Utc::now().timestamp();
        let claims = InternalClaims {
            iss: "eex".into(),
            sub: sub.into(),
            role: "admin".into(),
            auth_mode: "plex".into(),
            server_id: "srv".into(),
            device_id: None,
            req_id: "r1".into(),
            iat: now,
            exp: now + 60,
        };
        let jwe = internal_principal::encrypt_with_secret(PRINCIPAL_SECRET.as_bytes(), &claims);
        self.http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .header("authorization", format!("Bearer {jwe}"))
            .send()
            .await
            .unwrap()
    }

    pub async fn grant(&self, number: &str, sub: &str, query: &str) -> Grant {
        let path = format!("/api/iptv/stream/live/{}/grant{query}", self.id(number));
        let r = self.send("POST", &path, sub).await;
        assert_eq!(r.status(), StatusCode::OK, "{}", r.text().await.unwrap());
        let v: Value = r.json().await.unwrap();
        Grant {
            url: v["url"].as_str().unwrap().into(),
            session: v["sessionId"].as_str().unwrap_or("").into(),
        }
    }

    pub async fn playlist(&self, g: &Grant, sub: &str, extra: &str) -> (StatusCode, String) {
        let r = self.send("GET", &format!("{}{extra}", g.url), sub).await;
        (r.status(), r.text().await.unwrap())
    }

    /// Fetch the first listed segment.
    pub async fn segment(&self, playlist: &str, n: usize, sub: &str) -> Vec<u8> {
        let url = playlist
            .lines()
            .filter(|l| l.starts_with("/api"))
            .nth(n)
            .unwrap_or_else(|| panic!("segment {n} of {playlist}"));
        let r = self.send("GET", url, sub).await;
        assert_eq!(r.status(), StatusCode::OK);
        r.bytes().await.unwrap().to_vec()
    }
}

/// Timing by part, for whoever works on this file. Not a published figure:
///
/// ```text
/// TUNER_BROADCASTS=/path/to/broadcasts cargo test --release -p iptv --lib \
///   live_tests::timings -- --ignored --exact --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement; needs ffmpeg and TUNER_BROADCASTS"]
async fn timings() {
    let dir = PathBuf::from(std::env::var("TUNER_BROADCASTS").unwrap());
    let rounds: usize = std::env::var("ROUNDS").map_or(8, |v| v.parse().unwrap());
    let ch = |n: &str, f: &str, v: &str| {
        let mut c = Channel::new(n, &format!("TEST-{n}"), dir.join(f));
        c.video_codec = v.into();
        c
    };
    let app = App::start(
        softtuner::Config {
            tuner_count: 4,
            channels: vec![
                ch("5.1", "ch5.1-1080i-mpeg2.ts", "MPEG2"),
                ch("7.1", "ch7.1-720p-mpeg2.ts", "MPEG2"),
                ch("9.2", "ch9.2-480i-mpeg2.ts", "MPEG2"),
                ch("11.1", "ch11.1-1080i-h264.ts", "H264"),
            ],
            ..Default::default()
        },
        &[("IPTV_TUNER_LINGER_SECS", "0"), ("IPTV_TUNER_WARM", "0")],
    )
    .await;
    let me = "plex:1";
    for warm in [true, false] {
        for number in ["5.1", "7.1", "9.2", "11.1"] {
            let mut rows: Vec<[f64; 4]> = Vec::new();
            for _ in 0..rounds {
                let mut hold = None;
                if warm {
                    let c = app
                        .tuners()
                        .candidates(&app.state.pool, app.id(number))
                        .await;
                    let c = c.unwrap().remove(0);
                    let pool = &app.tuners().leases;
                    hold = pool
                        .join(&c.device_id, c.stream_id, Purpose::Warm, "w")
                        .ok();
                    app.tuners().hubs.open(&c);
                    tokio::time::sleep(Duration::from_millis(5000)).await;
                }
                let t0 = Instant::now();
                let ms = |t: Instant| t.duration_since(t0).as_secs_f64() * 1e3;
                let g = app.grant(number, me, "?client=web").await;
                let granted = ms(Instant::now());
                let (st, text) = app.playlist(&g, me, "").await;
                assert_eq!(st, StatusCode::OK, "{text}");
                let listed = ms(Instant::now());
                let seg = app.segment(&text, 0, me).await;
                assert!(seg.len() > 1000);
                let got = ms(Instant::now());
                // Four seconds of media in hand: how thin the start is.
                let mut full = 0.0;
                for _ in 0..200 {
                    let (_, t) = app.playlist(&g, me, "").await;
                    if seconds(&t) >= 3.0 {
                        full = ms(Instant::now());
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                rows.push([granted, listed, got, full]);
                app.send("DELETE", &format!("/api/iptv/sessions/{}", g.session), me)
                    .await;
                drop(hold);
                tokio::time::sleep(Duration::from_millis(900)).await;
            }
            let pick = |i: usize, q: f64| {
                let mut v: Vec<f64> = rows.iter().map(|r| r[i]).collect();
                v.sort_by(f64::total_cmp);
                v[((v.len() - 1) as f64 * q).round() as usize]
            };
            println!(
                "{} {number}: grant {:.0} | first playlist p50 {:.0} max {:.0} | segment in hand p50 {:.0} max {:.0} | 3 s listed p50 {:.0} max {:.0}",
                if warm { "warm" } else { "cold" },
                pick(0, 0.5),
                pick(1, 0.5),
                pick(1, 1.0),
                pick(2, 0.5),
                pick(2, 1.0),
                pick(3, 0.5),
                pick(3, 1.0),
            );
        }
    }
}

/// Seconds of media a playlist lists.
fn seconds(playlist: &str) -> f64 {
    playlist
        .lines()
        .filter_map(|l| {
            l.strip_prefix("#EXTINF:")?
                .split(',')
                .next()?
                .parse::<f64>()
                .ok()
        })
        .sum()
}
