//! Whole customers moved through the real server. The mover's own generator
//! makes a true customer and damages their export; the export goes in over
//! HTTP; then what the DATABASE and the billing engine hold is read back and
//! judged against the truth by the mover's own scorer. After that everybody
//! gets a card, the clock runs past the renewals, and every first charge has
//! to fall on the true instant with the true amount, and nobody else's card
//! may be touched.
//!
//!   cargo test -p studio --release --test mover_e2e -- --ignored --nocapture
//!
//! runs hundreds of broken bundles, and one of 50,000 members with time and
//! memory. A small version runs with the ordinary tests.

mod common;
mod moving;

use common::*;
use moving::*;
use serde_json::json;
use std::time::Instant;
use studio_mover::check::generate::{AS_OF, GenConfig, generate};

/// Move `n` broken customers onto one server and judge all of them.
async fn many(first_seed: u64, n: u64, thorough: bool) -> Totals {
    let h = Harness::new().await;
    h.state.db.billing().freeze_clock(Some(AS_OF));
    let mut moved = Vec::new();
    let mut t = Totals::default();
    for seed in first_seed..first_seed + n {
        let g = generate(&GenConfig {
            seed,
            members: 8 + (seed as usize * 13) % 50,
            corrupt: !seed.is_multiple_of(10),
        });
        let studio = studio(&h, &format!("s{seed}")).await;
        let answers = answers_for(&h, &studio, &g, seed).await;
        let before = if thorough {
            rows(&studio).await
        } else {
            vec![]
        };
        let p = preview(&h, &studio, &g, &answers, true).await;
        if thorough {
            assert_eq!(before, rows(&studio).await, "a preview changed something");
        }
        apply(&h, &studio, &p).await;
        judge(&h, &studio, &g, &mut t).await;
        moved.push((studio, g, answers));
    }
    charges(&h, &moved, &mut t).await;
    t
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn broken_exports_arrive_right_or_are_held() {
    let t = many(1, 25, true).await;
    println!("{t}");
    t.assert_nothing_wrong();
    assert!(
        t.first_charges > 50,
        "the check has to have something to check"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "hundreds of bundles: minutes"]
async fn hundreds_of_broken_exports() {
    let start = Instant::now();
    let n: u64 = std::env::var("BUNDLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400);
    let first: u64 = std::env::var("FIRST_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000);
    let mut t = Totals::default();
    let runs = (0..4).map(|i| tokio::spawn(many(first + i * n, n / 4, false)));
    for r in futures_util::future::join_all(runs).await {
        t.add(r.expect("one of the servers failed"));
    }
    println!("{n} bundles in {:?}\n{t}", start.elapsed());
    t.assert_nothing_wrong();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "50,000 members: minutes"]
async fn fifty_thousand_members() {
    let members: usize = std::env::var("MEMBERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50_000);
    // The first damaged export that still has renewals to get wrong. (Many
    // have no readable date at all, and then everything is held.)
    let (seed, g) = (7_700..)
        .map(|seed| {
            let corrupt = true;
            (
                seed,
                generate(&GenConfig {
                    seed,
                    members,
                    corrupt,
                }),
            )
        })
        .find(|(_, g)| {
            let (plan, _) = studio_mover::run_move(&g.bundle, &g.options).unwrap();
            let renewing = |x: &&studio_mover::model::PlanSubscription| {
                x.next_renewal_at.is_some()
                    && x.billing_platform == "stripe"
                    && plan
                        .plans
                        .iter()
                        .any(|p| Some(&p.id) == x.plan_id.as_ref() && p.needs_human.is_empty())
            };
            plan.subscriptions.iter().filter(renewing).count() > members / 5
        })
        .unwrap();
    println!("seed {seed}");
    let size: usize = g.bundle.0.values().map(Vec::len).sum();
    println!(
        "{members} members, {size} bytes, damage: {}",
        g.classes.join(", ")
    );
    let h = Harness::new().await;
    h.state.db.billing().freeze_clock(Some(AS_OF));
    let s = studio(&h, "big").await;
    let base = memory_mb("VmRSS");
    let clock = Instant::now();
    let answers = answers_for(&h, &s, &g, seed).await;
    println!(
        "upload and first preview: {:?}, memory {base} MB before, {} MB peak",
        clock.elapsed(),
        memory_mb("VmHWM")
    );
    let clock = Instant::now();
    let p = preview(&h, &s, &g, &answers, true).await;
    println!("preview: {:?}", clock.elapsed());
    // Another studio goes on working meanwhile: how long is it kept waiting?
    let other = studio(&h, "other").await;
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = tokio::spawn({
        let (db, done) = (other.db.clone(), done.clone());
        async move {
            let mut worst = std::time::Duration::ZERO;
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                let one = Instant::now();
                db.add_usage(1, 1, 1)
                    .await
                    .expect("another studio could not write");
                worst = worst.max(one.elapsed());
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            worst
        }
    });
    let clock = Instant::now();
    apply(&h, &s, &p).await;
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    println!(
        "another studio's write waited at most {:?}",
        writer.await.unwrap()
    );
    println!(
        "apply: {:?}, peak {} MB",
        clock.elapsed(),
        memory_mb("VmHWM")
    );
    let mut t = Totals::default();
    judge(&h, &s, &g, &mut t).await;
    let clock = Instant::now();
    charges(&h, &[(s, g, answers)], &mut t).await;
    println!("a year of renewals: {:?}\n{t}", clock.elapsed());
    t.assert_nothing_wrong();
    assert!(t.first_charges as usize > members / 10);
}

#[tokio::test]
async fn nothing_is_applied_that_was_not_previewed_and_confirmed() {
    let h = Harness::new().await;
    h.state.db.billing().freeze_clock(Some(AS_OF));
    let g = generate(&GenConfig {
        seed: 10,
        members: 12,
        corrupt: false,
    });
    let s = studio(&h, "one").await;
    let id = upload(&h, &s, &g, false).await;
    let ask = |what: &'static str, body: serde_json::Value| {
        let (h, s, id) = (&h, &s, id.clone());
        async move {
            h.json(
                axum::http::Method::POST,
                &s.host,
                &format!("/api/admin/move/{id}/{what}"),
                Some(&s.owner),
                body,
            )
            .await
        }
    };
    let yes =
        |d: &str| json!({"digest": d, "date_order_confirmed": true, "time_zone_confirmed": true});
    // Before a preview.
    assert_eq!(ask("apply", yes("")).await.status, 409);
    let p = ask("preview", json!({"cut_over": true})).await.json();
    let digest = p["digest"].as_str().unwrap().to_string();
    // Without the owner's word on the two things a file cannot prove.
    for missing in ["date_order_confirmed", "time_zone_confirmed"] {
        let mut b = yes(&digest);
        b.as_object_mut().unwrap().remove(missing);
        let r = ask("apply", b).await;
        assert_eq!(
            (r.status.as_u16(), r.json()["field"].as_str()),
            (400, Some(missing))
        );
    }
    assert_eq!(ask("apply", yes("0000")).await.status, 409);
    // Another file arrives: the preview no longer counts.
    let put = |name: &'static str, body: &'static [u8]| {
        let (h, s, id) = (&h, &s, id.clone());
        async move {
            h.send(Req {
                method: Some(axum::http::Method::PUT),
                host: s.host.clone(),
                uri: format!("/api/admin/move/{id}/files?name={name}"),
                login: Some(s.owner.clone()),
                raw: Some((body.to_vec(), "application/octet-stream")),
                ..Default::default()
            })
            .await
        }
    };
    assert_eq!(put("notes.txt", b"hello").await.status, 200);
    assert_eq!(ask("apply", yes(&digest)).await.status, 409);
    let p = ask("preview", json!({"cut_over": true})).await.json();
    let second = p["digest"].as_str().unwrap().to_string();
    assert_ne!(digest, second);
    // Another setting is another preview.
    let p = ask(
        "preview",
        json!({"cut_over": true, "customers_zone": "Europe/Berlin"}),
    )
    .await
    .json();
    assert_ne!(p["digest"], json!(second));
    assert_eq!(ask("apply", yes(&second)).await.status, 409);
    // The stored bytes change behind the server's back: refused.
    let digest = p["digest"].as_str().unwrap().to_string();
    let dir = h.dir.path().join("moves").join(s.db.tenant_id().as_str());
    let blob = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    let original = std::fs::read(&blob).unwrap();
    std::fs::write(&blob, b"other").unwrap();
    assert!(!ask("apply", yes(&digest)).await.status.is_success());
    std::fs::write(&blob, original).unwrap();
    assert!(
        s.db.list_videos().await.unwrap().is_empty(),
        "nothing so far"
    );
    assert_eq!(
        ask("preview", json!({"customers_zone": "Mars/Base"}))
            .await
            .status,
        400
    );
    let p = ask("preview", json!({})).await.json();
    let digest = p["digest"].as_str().unwrap().to_string();
    assert_eq!(ask("apply", yes(&digest)).await.status, 200);
    assert_eq!(ask("apply", yes(&digest)).await.status, 409, "once");
    assert!(!dir.exists(), "the export is not kept");
    assert_eq!(put("late.csv", b"x").await.status, 409);
    // Size limits, plain and zipped.
    let h = Harness::with(|c| c.max_export_bytes = 1000).await;
    let s = studio(&h, "two").await;
    let start = h
        .json(
            axum::http::Method::POST,
            &s.host,
            "/api/admin/move",
            Some(&s.owner),
            json!({}),
        )
        .await;
    let id = start.json()["id"].as_str().unwrap().to_string();
    let put = |body: Vec<u8>| {
        let (h, s, id) = (&h, &s, id.clone());
        async move {
            h.send(Req {
                method: Some(axum::http::Method::PUT),
                host: s.host.clone(),
                uri: format!("/api/admin/move/{id}/files?name=a.csv"),
                login: Some(s.owner.clone()),
                raw: Some((body, "application/octet-stream")),
                ..Default::default()
            })
            .await
            .status
            .as_u16()
        }
    };
    assert_eq!(put(vec![b'x'; 1001]).await, 413);
    let bomb = zipped(&[("a.csv".to_string(), vec![0u8; 500_000])]);
    assert!(bomb.len() < 1000);
    assert_eq!(put(bomb).await, 413);
    assert_eq!(put(b"PK\x03\x04 not a zip".to_vec()).await, 400);
    let files = std::fs::read_dir(h.dir.path().join("moves").join(s.db.tenant_id().as_str()));
    assert_eq!(files.map(|d| d.count()).unwrap_or(0), 0);
    assert_eq!(
        std::fs::read_dir(h.dir.path().join("work"))
            .unwrap()
            .count(),
        0
    );
}
