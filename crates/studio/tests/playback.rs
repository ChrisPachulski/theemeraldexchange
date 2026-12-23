//! Entitlements, playback grants, signed URLs, usage counters, the import.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use serde_json::json;
use studio::ids::now;
use studio::media::token::{self, PlaybackClaims};

async fn play(h: &Harness, f: &Fixture, video: &str, login: Option<&Login>) -> Resp {
    h.json(
        Method::POST,
        &f.host,
        &format!("/api/videos/{video}/play"),
        login,
        json!({}),
    )
    .await
}

#[tokio::test]
async fn entitlement_matrix() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let member = h.session_for(&a.id, &a.member_id).await; // active subscription
    let guest = h.session_for(&a.id, &a.guest_id).await; // expired rental only
    let owner = h.session_for(&a.id, &a.owner_id).await;

    assert_eq!(
        play(&h, &a, &a.video_free, None).await.status,
        StatusCode::OK,
        "free title, signed out"
    );
    assert_eq!(
        play(&h, &a, &a.video_paid, None).await.status,
        StatusCode::UNAUTHORIZED,
        "paid title, signed out"
    );
    assert_eq!(
        play(&h, &a, &a.video_paid, Some(&guest)).await.status,
        StatusCode::PAYMENT_REQUIRED,
        "no subscription, rental expired"
    );
    assert_eq!(
        play(&h, &a, &a.video_free, Some(&guest)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        play(&h, &a, &a.video_paid, Some(&member)).await.status,
        StatusCode::OK,
        "active subscription"
    );
    assert_eq!(
        play(&h, &a, &a.video_paid, Some(&owner)).await.status,
        StatusCode::OK,
        "staff"
    );
    assert_eq!(
        play(&h, &a, &a.video_draft, Some(&owner)).await.status,
        StatusCode::NOT_FOUND,
        "drafts are not playable"
    );
    assert_eq!(
        play(&h, &a, "v_nope", Some(&member)).await.status,
        StatusCode::NOT_FOUND
    );

    // A rental that has not run out grants that one title.
    a.db.grant_rental(&a.guest_id, &a.video_paid, now() + 3600)
        .await
        .unwrap();
    assert_eq!(
        play(&h, &a, &a.video_paid, Some(&guest)).await.status,
        StatusCode::OK,
        "live rental"
    );
    let other = add_live_video(&h, &a, "second", false).await;
    assert_eq!(
        play(&h, &a, &other, Some(&guest)).await.status,
        StatusCode::PAYMENT_REQUIRED,
        "a rental covers one title"
    );

    // A subscription whose renewal instant has passed, or that is canceled, stops granting.
    a.db.set_subscription(&a.member_id, &a.plan, "active", Some(now() - 1))
        .await
        .unwrap();
    // (the imported subscription in the fixture belongs to another member)
    assert_eq!(
        play(&h, &a, &a.video_paid, Some(&member)).await.status,
        StatusCode::PAYMENT_REQUIRED,
        "renewal instant passed"
    );
    a.db.set_subscription(&a.member_id, &a.plan, "canceled", Some(now() + 3600))
        .await
        .unwrap();
    assert_eq!(
        play(&h, &a, &a.video_paid, Some(&member)).await.status,
        StatusCode::PAYMENT_REQUIRED,
        "canceled"
    );
    a.db.set_subscription(&a.member_id, &a.plan, "active", Some(now() + 3600))
        .await
        .unwrap();
    assert_eq!(
        play(&h, &a, &a.video_paid, Some(&member)).await.status,
        StatusCode::OK
    );

    // Publish schedule: a future time hides the title; a past time shows it.
    let patch = |at: i64| {
        let (h, a, owner) = (&h, &a, &owner);
        async move {
            h.json(
                Method::PATCH,
                &a.host,
                &format!("/api/admin/videos/{}", a.video_free),
                Some(owner),
                json!({"publish_at": at}),
            )
            .await
            .status
        }
    };
    assert_eq!(patch(now() + 3600).await, StatusCode::OK);
    assert_eq!(
        play(&h, &a, &a.video_free, None).await.status,
        StatusCode::NOT_FOUND,
        "scheduled for later"
    );
    assert!(
        !h.get(&a.host, "/api/catalogue", None)
            .await
            .text()
            .contains(&a.video_free)
    );
    assert_eq!(patch(now() - 5).await, StatusCode::OK);
    assert_eq!(
        play(&h, &a, &a.video_free, None).await.status,
        StatusCode::OK
    );
    // Unpublish hides it again.
    h.json(
        Method::PATCH,
        &a.host,
        &format!("/api/admin/videos/{}", a.video_free),
        Some(&owner),
        json!({"state": "draft"}),
    )
    .await;
    assert_eq!(
        play(&h, &a, &a.video_free, None).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn members_only_catalogue_is_closed_to_visitors() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "members", "invite").await;
    let guest = h.session_for(&a.id, &a.guest_id).await;
    assert_eq!(
        h.get(&a.host, "/api/catalogue", None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.get(&a.host, &format!("/api/videos/{}", a.video_free), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        play(&h, &a, &a.video_free, None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.get(&a.host, &format!("/media/thumb/{}", a.video_free), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        h.get(&a.host, "/api/catalogue", Some(&guest)).await.status,
        StatusCode::OK
    );
    // Invite-only: the public sign-up door is shut.
    let su = h
        .json(
            Method::POST,
            &a.host,
            "/api/auth/signup",
            None,
            json!({"email": "walkin@x.test", "password": "long enough pw"}),
        )
        .await;
    assert_eq!(su.status, StatusCode::FORBIDDEN);
    assert!(a.db.user_by_email("walkin@x.test").await.unwrap().is_none());
}

#[tokio::test]
async fn catalogue_search_tags_and_collections() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let all = h.get(&a.host, "/api/catalogue", None).await.json();
    assert_eq!(
        all["videos"].as_array().unwrap().len(),
        2,
        "two live titles; the draft and the imported one are not listed"
    );
    assert_eq!(
        all["collections"][0]["video_ids"],
        json!([a.video_paid, a.video_free]),
        "collection keeps its order"
    );
    assert!(
        all["videos"][0].get("storage_bytes").is_none() && all["videos"][0].get("state").is_none(),
        "no staff fields in the public view"
    );
    let by_title = h
        .get(&a.host, "/api/catalogue?q=paidtitle", None)
        .await
        .json();
    assert_eq!(by_title["videos"].as_array().unwrap().len(), 1);
    assert_eq!(by_title["videos"][0]["id"], a.video_paid);
    let by_tag = h
        .get(&a.host, "/api/catalogue?tag=canaryaaa%20cat%20tag", None)
        .await
        .json();
    assert_eq!(by_tag["videos"].as_array().unwrap().len(), 2);
    // LIKE wildcards are literals, and a search never reaches drafts.
    assert_eq!(
        h.get(&a.host, "/api/catalogue?q=%25", None).await.json()["videos"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        h.get(&a.host, "/api/catalogue?q=drafttitle", None)
            .await
            .json()["videos"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        h.get(&a.host, "/api/catalogue?q=_", None).await.json()["videos"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "underscore is a literal that the canary titles contain"
    );

    // Reorder the collection.
    let owner = h.session_for(&a.id, &a.owner_id).await;
    let r = h
        .json(
            Method::PUT,
            &a.host,
            &format!("/api/admin/collections/{}/items", a.collection),
            Some(&owner),
            json!({"video_ids": [a.video_free, a.video_paid, "v_not_mine"]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        h.get(&a.host, "/api/catalogue", None).await.json()["collections"][0]["video_ids"],
        json!([a.video_free, a.video_paid])
    );
}

#[tokio::test]
async fn signed_urls_serve_only_what_was_granted() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;
    let member = h.session_for(&a.id, &a.member_id).await;
    let grant = play(&h, &a, &a.video_paid, Some(&member)).await.json();
    let manifest = grant["manifest_url"].as_str().unwrap().to_string();
    let prefix = manifest.trim_end_matches("master.m3u8").to_string();
    assert!(grant["expires_at"].as_i64().unwrap() > now());

    // The player needs no cookie: the token in the URL is the authority.
    let master = h.get(&a.host, &manifest, None).await;
    assert_eq!(master.status, StatusCode::OK);
    assert_eq!(
        master.header("content-type"),
        "application/vnd.apple.mpegurl"
    );
    assert_eq!(master.header("referrer-policy"), "no-referrer");
    let seg = h
        .get(&a.host, &format!("{prefix}v0/seg_00000.m4s"), None)
        .await;
    assert_eq!(seg.status, StatusCode::OK);
    assert!(seg.text().starts_with("SEGMENT-0123456789"));
    assert_eq!(seg.header("content-type"), "video/iso.segment");
    // Byte ranges.
    let part = h
        .send(Req {
            host: a.host.clone(),
            uri: format!("{prefix}v0/seg_00000.m4s"),
            headers: vec![("range".into(), "bytes=8-11".into())],
            ..Default::default()
        })
        .await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.text(), "0123");
    assert!(part.header("content-range").starts_with("bytes 8-11/"));

    // Same token on the other tenant's host: nothing.
    assert_eq!(
        h.get(&b.host, &manifest, None).await.status,
        StatusCode::NOT_FOUND
    );
    // Only allow-listed file names; the source file and thumbnails are not reachable this way.
    for path in [
        "source",
        "../source",
        "thumb.jpg",
        "v0/../../source",
        "v0/seg_0.m4s",
        "%2e%2e%2fsource",
    ] {
        assert_eq!(
            h.get(&a.host, &format!("{prefix}{path}"), None)
                .await
                .status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    // Token arithmetic.
    let tok = prefix
        .trim_start_matches("/media/hls/")
        .trim_end_matches('/')
        .to_string();
    let secret = h.state.secret;
    assert!(token::verify(&secret, &a.id, &tok, now()).is_some());
    assert!(
        token::verify(&secret, &b.id, &tok, now()).is_none(),
        "not valid for another tenant"
    );
    assert!(
        token::verify(&secret, &a.id, &tok, now() + 13 * 3600).is_none(),
        "expires"
    );
    let mut flipped = tok.clone().into_bytes();
    let last = flipped.len() - 1;
    flipped[last] = if flipped[last] == b'A' { b'B' } else { b'A' };
    assert!(
        token::verify(&secret, &a.id, &String::from_utf8(flipped).unwrap(), now()).is_none(),
        "tampered signature"
    );
    assert!(
        token::verify(&[7u8; 32], &a.id, &tok, now()).is_none(),
        "different server secret"
    );
    let claims = token::verify(&secret, &a.id, &tok, now()).unwrap();
    assert_eq!(
        (claims.video_id.as_str(), claims.member.as_str()),
        (a.video_paid.as_str(), a.member_id.as_str()),
        "token names the video and the member"
    );
    let expired = token::sign(
        &secret,
        &a.id,
        &PlaybackClaims {
            video_id: a.video_paid.clone(),
            member: a.member_id.clone(),
            expires_at: now() - 1,
        },
    );
    assert_eq!(
        h.get(&a.host, &format!("/media/hls/{expired}/master.m3u8"), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // A token for one video does not open another video of the same tenant.
    let free_tok = play(&h, &a, &a.video_free, None).await.json()["manifest_url"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        h.get(&a.host, &free_tok, None)
            .await
            .text()
            .contains("CANARYAAA_CAT_FILE_master")
    );
    assert_ne!(free_tok, manifest);
}

#[tokio::test]
async fn usage_counters_are_per_tenant() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;
    let owner = h.session_for(&a.id, &a.owner_id).await;
    let member = h.session_for(&a.id, &a.member_id).await;
    let before = h
        .get(&a.host, "/api/admin/usage", Some(&owner))
        .await
        .json();
    let b_before = b.db.usage().await.unwrap();

    let manifest = play(&h, &a, &a.video_paid, Some(&member)).await.json()["manifest_url"]
        .as_str()
        .unwrap()
        .to_string();
    let prefix = manifest.trim_end_matches("master.m3u8").to_string();
    let mut served = 0u64;
    for f in [
        "master.m3u8",
        "v0/index.m3u8",
        "v0/init_0.mp4",
        "v0/seg_00000.m4s",
    ] {
        served += h
            .get(&a.host, &format!("{prefix}{f}"), None)
            .await
            .body
            .len() as u64;
    }
    assert_eq!(
        h.json(
            Method::POST,
            &a.host,
            &format!("/api/videos/{}/progress", a.video_paid),
            Some(&member),
            json!({"position_secs": 42})
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        h.get(
            &a.host,
            &format!("/api/videos/{}", a.video_paid),
            Some(&member)
        )
        .await
        .json()["resume_at"],
        42
    );

    let after = h
        .get(&a.host, "/api/admin/usage", Some(&owner))
        .await
        .json();
    assert_eq!(
        after["bandwidth_bytes"].as_u64().unwrap() - before["bandwidth_bytes"].as_u64().unwrap(),
        served,
        "bandwidth is the bytes served"
    );
    assert_eq!(
        after["plays"].as_i64().unwrap() - before["plays"].as_i64().unwrap(),
        1
    );
    assert_eq!(
        after["storage_bytes"], 8192,
        "two packaged titles of 4096 bytes each in the fixture"
    );
    assert!(after["days"].as_array().unwrap().len() == 1 && after["minutes_watched"].is_number());
    // Watch time: the fixture reported progress moments ago, so the gap is small and counted.
    let gap =
        after["watched_seconds"].as_i64().unwrap() - before["watched_seconds"].as_i64().unwrap();
    assert!((0..=60).contains(&gap), "{gap}");
    // B's counters did not move.
    let b_after = b.db.usage().await.unwrap();
    assert_eq!(
        (
            b_before.bandwidth_bytes,
            b_before.plays,
            b_before.watched_seconds
        ),
        (
            b_after.bandwidth_bytes,
            b_after.plays,
            b_after.watched_seconds
        )
    );
    // The operator sees both, separately.
    let op = h
        .send(Req {
            host: BASE.into(),
            uri: "/api/platform/tenants".into(),
            headers: h.operator(),
            ..Default::default()
        })
        .await
        .json();
    let row = |slug: &str| {
        op["tenants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["slug"] == slug)
            .unwrap()
            .clone()
    };
    assert_eq!(
        row("alpha")["usage"]["bandwidth_bytes"],
        after["bandwidth_bytes"]
    );
    assert_eq!(
        row("bravo")["usage"]["bandwidth_bytes"].as_i64().unwrap(),
        b_after.bandwidth_bytes
    );
}

#[tokio::test]
async fn import_is_idempotent_and_scoped() {
    let h = Harness::new().await;
    let a = seed_tenant(&h, "alpha", "AAA", "public", "open").await;
    let b = seed_tenant(&h, "bravo", "BBB", "public", "open").await;
    let owner = h.session_for(&a.id, &a.owner_id).await;
    let b_before = b.db.debug_dump().await.unwrap();
    let renew = now() + 10 * 86_400;
    let doc = json!({
        "tenant_id": b.id.as_str(),
        "videos": [
            {"source_id": "mv-1", "title": "Imported One", "description": "d", "free": true, "published": true, "tags": ["Yoga", "yoga", "Beginner"]},
            {"source_id": "mv-2", "title": "Imported Two", "tenant_id": b.id.as_str()},
            {"source_id": "", "title": "no id"},
        ],
        "plans": [{"source_id": "pl-1", "name": "Monthly", "price_cents": 1500, "currency": "usd", "interval": "month"}],
        "members": [
            {"source_id": "mem-1", "email": "Ann@Example.Test", "name": "Ann"},
            {"source_id": "mem-2", "email": "not an email"},
            {"source_id": "mem-3", "email": a.member_email},
        ],
        "subscriptions": [
            {"source_id": "sub-1", "member_source_id": "mem-1", "plan_source_id": "pl-1", "status": "active", "next_renewal_at": renew},
            {"source_id": "sub-2", "member_source_id": "ghost", "plan_source_id": "pl-1"},
        ],
    });
    let first = h
        .json(
            Method::POST,
            &a.host,
            "/api/admin/import",
            Some(&owner),
            doc.clone(),
        )
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    let r1 = first.json();
    assert_eq!(
        (
            r1["videos_created"].as_i64(),
            r1["plans_created"].as_i64(),
            r1["members_created"].as_i64(),
            r1["subscriptions_created"].as_i64()
        ),
        (Some(2), Some(1), Some(1), Some(1))
    );
    assert_eq!(
        r1["members_updated"], 1,
        "an existing account with the same email is linked, not duplicated"
    );
    assert_eq!(r1["skipped"].as_array().unwrap().len(), 3);
    let rows1 = a.db.debug_dump().await.unwrap();

    // Same document again: nothing new, same ids.
    let r2 = h
        .json(
            Method::POST,
            &a.host,
            "/api/admin/import",
            Some(&owner),
            doc.clone(),
        )
        .await
        .json();
    assert_eq!(
        (
            r2["videos_created"].as_i64(),
            r2["plans_created"].as_i64(),
            r2["members_created"].as_i64(),
            r2["subscriptions_created"].as_i64()
        ),
        (Some(0), Some(0), Some(0), Some(0))
    );
    assert_eq!(
        (
            r2["videos_updated"].as_i64(),
            r2["subscriptions_updated"].as_i64()
        ),
        (Some(2), Some(1))
    );
    let rows2 = a.db.debug_dump().await.unwrap();
    for table in ["users", "plans", "subscriptions", "video_tags"] {
        assert_eq!(
            rows1[table], rows2[table],
            "{table} unchanged by the second import"
        );
    }
    assert_eq!(rows1["videos"].len(), rows2["videos"].len());

    // The linked member kept their password and role; the imported member can
    // watch because of the imported subscription and its renewal instant.
    assert!(h.login(&a.host, &a.member_email, PASSWORD).await.is_some());
    let ann =
        a.db.user_by_email("ann@example.test")
            .await
            .unwrap()
            .unwrap();
    assert!(
        !ann.has_password,
        "imported members set a password with a one-time link"
    );
    assert!(a.db.has_active_subscription(&ann.id, now()).await.unwrap());
    assert!(
        !a.db
            .has_active_subscription(&ann.id, renew + 1)
            .await
            .unwrap(),
        "access ends at the renewal instant unless billing moves it"
    );
    let ann_login = h.session_for(&a.id, &ann.id).await;
    assert_eq!(
        play(&h, &a, &a.video_paid, Some(&ann_login)).await.status,
        StatusCode::OK
    );
    // A changed document updates in place.
    let mut doc2 = doc.clone();
    doc2["subscriptions"][0]["status"] = json!("canceled");
    doc2["videos"][0]["title"] = json!("Imported One (renamed)");
    h.json(
        Method::POST,
        &a.host,
        "/api/admin/import",
        Some(&owner),
        doc2,
    )
    .await;
    assert_eq!(
        play(&h, &a, &a.video_paid, Some(&ann_login)).await.status,
        StatusCode::PAYMENT_REQUIRED
    );
    assert!(
        format!("{:?}", a.db.debug_dump().await.unwrap()["videos"])
            .contains("Imported One (renamed)")
    );

    // `tenant_id` in the body did nothing: B is untouched.
    assert_eq!(b.db.debug_dump().await.unwrap(), b_before);
    // The operator entry point imports into the tenant it names.
    let op = h
        .send(Req {
            method: Some(Method::POST),
            host: BASE.into(),
            uri: format!("/api/platform/tenants/{}/import", b.id.as_str()),
            headers: h.operator(),
            json: Some(doc.to_string()),
            ..Default::default()
        })
        .await;
    assert_eq!(op.status, StatusCode::OK);
    assert!(
        b.db.user_by_email("ann@example.test")
            .await
            .unwrap()
            .is_some()
    );
    assert_ne!(
        b.db.user_by_email("ann@example.test")
            .await
            .unwrap()
            .unwrap()
            .id,
        ann.id
    );
}
