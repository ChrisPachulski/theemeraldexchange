//! `studio demo`: three sample tenants with different looks, a few synthetic
//! videos made with ffmpeg's test sources, packaged through the real ingest
//! path, served on localhost.

use crate::billing::What;
use crate::billing::payments::PaymentsChoice;
use crate::config::Config;
use crate::db::{BrandingPatch, ImportDoc, Role, VideoPatch, plan_spec};
use crate::ids::now;
use crate::media::jobs;
use crate::media::store::MediaKey;
use crate::state::AppState;
use std::path::{Path, PathBuf};
use studio_billing::{Currency, PlatformFee};
use tokio::process::Command;

struct DemoVideo {
    title: &'static str,
    description: &'static str,
    free: bool,
    tags: &'static [&'static str],
    /// ffmpeg lavfi video source.
    source: &'static str,
    tone_hz: u32,
}

struct DemoTenant {
    slug: &'static str,
    name: &'static str,
    kind: &'static str,
    tagline: &'static str,
    colors: [&'static str; 4],
    font: &'static str,
    visibility: &'static str,
    plan: (&'static str, i64, &'static str),
    series: (&'static str, &'static str),
    videos: &'static [DemoVideo],
}

const TENANTS: &[DemoTenant] = &[
    DemoTenant {
        slug: "pulse",
        name: "Pulse Fitness Studio",
        kind: "fitness studio",
        tagline: "Train at home with the coaches you know from the studio.",
        colors: ["#c2410c", "#fde047", "#fffbf5", "#1c1917"],
        font: "geometric",
        visibility: "public",
        plan: ("Studio Pass", 1900, "month"),
        series: ("4-Week Kickstart", "series"),
        videos: &[
            DemoVideo {
                title: "Morning Mobility Flow",
                description: "Ten easy minutes to loosen hips and shoulders. Free for everyone.",
                free: true,
                tags: &["mobility", "beginner"],
                source: "testsrc2",
                tone_hz: 330,
            },
            DemoVideo {
                title: "HIIT 20: Full Body",
                description: "Twenty minutes, no equipment, all effort.",
                free: false,
                tags: &["hiit", "strength"],
                source: "smptehdbars",
                tone_hz: 440,
            },
            DemoVideo {
                title: "Core Strength Basics",
                description: "Slow, controlled core work for week one.",
                free: false,
                tags: &["core", "beginner"],
                source: "rgbtestsrc",
                tone_hz: 550,
            },
        ],
    },
    DemoTenant {
        slug: "stillwater",
        name: "Stillwater Teachings",
        kind: "faith teacher",
        tagline: "Weekly talks and guided reflections.",
        colors: ["#1e3a8a", "#d4a017", "#f8fafc", "#0f172a"],
        font: "serif",
        visibility: "members",
        plan: ("Supporter", 800, "month"),
        series: ("The Quiet Hour", "series"),
        videos: &[
            DemoVideo {
                title: "On Gratitude",
                description: "An introductory talk, open to every member.",
                free: true,
                tags: &["talks"],
                source: "mandelbrot",
                tone_hz: 262,
            },
            DemoVideo {
                title: "The Quiet Hour, Part 1",
                description: "Beginning a practice of stillness.",
                free: false,
                tags: &["series", "practice"],
                source: "testsrc",
                tone_hz: 294,
            },
            DemoVideo {
                title: "The Quiet Hour, Part 2",
                description: "Carrying stillness into a busy week.",
                free: false,
                tags: &["series", "practice"],
                source: "yuvtestsrc",
                tone_hz: 349,
            },
        ],
    },
    DemoTenant {
        slug: "lantern",
        name: "Lantern Films",
        kind: "small film catalogue",
        tagline: "Independent shorts and features, straight from the filmmakers.",
        colors: ["#e11d48", "#22d3ee", "#0b0b10", "#f4f4f5"],
        font: "slab",
        visibility: "public",
        plan: ("All Films", 1200, "month"),
        series: ("Festival Selection", "collection"),
        videos: &[
            DemoVideo {
                title: "Trailer: Winter Season",
                description: "A free look at this season's films.",
                free: true,
                tags: &["trailer"],
                source: "smptebars",
                tone_hz: 220,
            },
            DemoVideo {
                title: "The Lighthouse Keeper",
                description: "A short film about a long night.",
                free: false,
                tags: &["short", "drama"],
                source: "pal75bars",
                tone_hz: 392,
            },
            DemoVideo {
                title: "Harbour at Dawn",
                description: "Documentary. One fishing town, one morning.",
                free: false,
                tags: &["documentary"],
                source: "testsrc2",
                tone_hz: 494,
            },
        ],
    },
];

const VIDEO_SECS: u32 = 20;

async fn synth_video(ffmpeg: &str, out: &Path, source: &str, tone_hz: u32) -> bool {
    Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!("{source}=size=1280x720:rate=30"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency={tone_hz}:duration={VIDEO_SECS}"))
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-f",
            "mp4",
        ])
        .args(["-t", &VIDEO_SECS.to_string()])
        .arg(out)
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

async fn synth_logo(ffmpeg: &str, out: &Path, color: &str) -> bool {
    Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!(
            "color=c=0x{}:s=96x96",
            color.trim_start_matches('#')
        ))
        .args(["-frames:v", "1", "-f", "image2", "-c:v", "png"])
        .arg(out)
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

pub struct DemoInfo {
    pub lines: Vec<String>,
}

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Wipe-and-create the demo data directory. Refuses to delete a directory it
/// did not create (no marker file).
pub fn prepare_dir(dir: &Path) -> Res<()> {
    let marker = dir.join(".studio-demo");
    if dir.exists() {
        if !marker.exists() && std::fs::read_dir(dir)?.next().is_some() {
            return Err(format!("{} exists and is not a demo directory", dir.display()).into());
        }
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(marker, "emerald studio demo data; safe to delete\n")?;
    Ok(())
}

pub fn demo_config(data_dir: PathBuf) -> Config {
    Config {
        base_domain: "localhost".into(),
        dev_mode: true,
        secure_cookies: false,
        data_dir,
        operator_token: Some(crate::ids::new_secret_token()),
        // Lighter than production so a debug build seeds quickly.
        argon2_m_kib: 8 * 1024,
        argon2_t: 1,
        auth_rate_max: 30,
        payments: PaymentsChoice::Test,
        billing_clock_control: true,
        platform_fee: PlatformFee {
            percent_bps: 500,
            ..Config::default().platform_fee
        },
        ..Config::default()
    }
}

/// Create the three tenants, their accounts and videos, and package them.
pub async fn seed(state: &AppState, port: u16) -> Res<DemoInfo> {
    let password = format!("demo-{}", &crate::ids::new_secret_token()[..10]);
    let hash = state.hasher.hash(&password).await;
    let platform = state.db.platform();
    let scratch = state.cfg.data_dir.join("demo-src");
    std::fs::create_dir_all(&scratch)?;
    let mut lines = vec![
        String::new(),
        "Emerald Studio demo is running.".into(),
        String::new(),
    ];
    let total: usize = TENANTS.iter().map(|t| t.videos.len()).sum();
    let mut done = 0;

    for t in TENANTS {
        let rec = platform.create_tenant(t.slug, t.name).await?;
        let db = state.db.tenant(&rec.id);
        let patch = BrandingPatch {
            tagline: Some(t.tagline.into()),
            color_primary: Some(t.colors[0].into()),
            color_accent: Some(t.colors[1].into()),
            color_bg: Some(t.colors[2].into()),
            color_text: Some(t.colors[3].into()),
            font: Some(t.font.into()),
            catalogue_visibility: Some(t.visibility.into()),
            terms_url: Some(format!("https://{}.example/terms", t.slug)),
            privacy_url: Some(format!("https://{}.example/privacy", t.slug)),
            support_email: Some(format!("help@{}.example", t.slug)),
            ..Default::default()
        };
        let branding = crate::branding::apply_patch(db.branding().await?, &patch)
            .map_err(|_| "demo branding invalid")?;
        db.update_branding(&branding).await?;
        let logo = scratch.join(format!("{}-logo.png", t.slug));
        if synth_logo(&state.cfg.ffmpeg_bin, &logo, t.colors[1]).await
            && let (Ok(bytes), Some(key)) = (std::fs::read(&logo), MediaKey::logo(&rec.id))
        {
            state.store.put_bytes(&key, &bytes).await?;
            db.set_logo_mime(Some("image/png")).await?;
        }

        db.create_user(
            &format!("owner@{}.example", t.slug),
            "Owner",
            Role::Owner,
            Some(&hash),
        )
        .await?;
        let member = db
            .create_user(
                &format!("member@{}.example", t.slug),
                "Sam Member",
                Role::Member,
                Some(&hash),
            )
            .await?;
        db.create_user(
            &format!("guest@{}.example", t.slug),
            "Gus Guest",
            Role::Member,
            Some(&hash),
        )
        .await?;
        let plan = db.create_plan(t.plan.0, t.plan.1, "USD", t.plan.2).await?;
        // Three billed members, so that moving the billing clock forward shows
        // a renewal, a failed card that recovers, and a member brought over
        // from another platform who has not given a card yet.
        let recovers = db
            .create_user(
                &format!("recovers@{}.example", t.slug),
                "Rita Recovers",
                Role::Member,
                Some(&hash),
            )
            .await?;
        let spec = plan_spec(&plan)?;
        for (user, card) in [(&member, "test_ok"), (&recovers, "test_recovers")] {
            let token = state
                .billing
                .payments()
                .and_then(|p| p.accept(card, studio_billing::Timestamp(now())))
                .ok_or("test payments are off")?;
            let user = user.id.clone();
            for what in [
                What::SetCard {
                    user: user.clone(),
                    token,
                },
                What::Subscribe {
                    user,
                    plan: spec.clone(),
                    trial_days: None,
                    coupon: None,
                },
            ] {
                let key = crate::ids::new_id("demo");
                state
                    .billing
                    .run(&db, &key, what)
                    .await
                    .map_err(|e| format!("demo billing: {e:?}"))?;
            }
        }
        let doc: ImportDoc = serde_json::from_value(serde_json::json!({
            "plans": [{ "source_id": "old-plan", "name": format!("{} (moved)", t.plan.0),
                        "price_cents": t.plan.1, "currency": "USD", "interval": t.plan.2 }],
            "members": [{ "source_id": "old-member", "name": "Ivy Imported",
                          "email": format!("imported@{}.example", t.slug) }],
            "subscriptions": [{ "source_id": "old-sub", "member_source_id": "old-member",
                                "plan_source_id": "old-plan", "next_renewal_at": now() + 10 * 86_400 }],
        }))?;
        db.import(&doc).await?;
        // The old plan serves those who came with it; new members take ours.
        for p in db.list_plans(true).await? {
            if p.id != plan.id {
                db.set_plan_active(&p.id, false).await?;
            }
        }
        if let Some(ivy) = db
            .user_by_email(&format!("imported@{}.example", t.slug))
            .await?
        {
            db.set_password_hash(&ivy.id, &hash).await?;
        }

        let series = db.create_collection(t.series.0, "", t.series.1).await?;
        let mut series_ids = Vec::new();
        for v in t.videos {
            done += 1;
            eprintln!(
                "  [{done}/{total}] {}: making and converting \"{}\"",
                t.name, v.title
            );
            let video = db.create_video(v.title, v.description, v.free).await?;
            let tags: Vec<String> = v.tags.iter().map(|s| s.to_string()).collect();
            let src = scratch.join(format!("{}.mp4", video.id));
            if !synth_video(&state.cfg.ffmpeg_bin, &src, v.source, v.tone_hz).await {
                return Err("ffmpeg could not make a test video (is ffmpeg installed?)".into());
            }
            jobs::ingest_source(state, &rec.id, &video.id, &src)
                .await
                .map_err(|_| "ingest failed")?;
            jobs::drain(state).await;
            db.update_video(
                &video.id,
                &VideoPatch {
                    state: Some("published".into()),
                    tags: Some(tags),
                    ..Default::default()
                },
            )
            .await?;
            if !v.free {
                series_ids.push(video.id.clone());
                db.set_offer(&video.id, Some(2 * 86_400), true, Some(399), Currency::Usd)
                    .await?;
                db.set_offer(&video.id, None, false, Some(1299), Currency::Usd)
                    .await?;
            }
        }
        db.set_collection_items(&series.id, &series_ids).await?;
        db.update_collection(
            &series.id,
            &crate::db::CollectionPatch {
                state: Some("published".into()),
                ..Default::default()
            },
        )
        .await?;

        let site = format!("http://{}.localhost:{port}", t.slug);
        lines.push(format!("  {} ({})", t.name, t.kind));
        lines.push(format!(
            "    site    {site}/      catalogue: {}",
            if t.visibility == "public" {
                "anyone can browse"
            } else {
                "members only"
            }
        ));
        lines.push(format!("    admin   {site}/admin"));
        lines.push(format!(
            "    owner   owner@{}.example    (admin; can watch everything)",
            t.slug
        ));
        lines.push(format!(
            "    member  member@{}.example   (subscribed, test card that works)",
            t.slug
        ));
        lines.push(format!(
            "    member  recovers@{}.example (subscribed; the card fails at the next renewal, then recovers)",
            t.slug
        ));
        lines.push(format!(
            "    member  imported@{}.example (moved from another platform, renews in 10 days, no card yet)",
            t.slug
        ));
        lines.push(format!(
            "    member  guest@{}.example    (no subscription: free titles only)",
            t.slug
        ));
        lines.push(String::new());
    }
    let _ = std::fs::remove_dir_all(&scratch);
    lines.push(format!("  Password for every demo account:  {password}"));
    lines.push(String::new());
    lines.push("  Payments are in TEST MODE: simulated, no card is ever asked for.".into());
    lines.push(
        "  Sign in as an owner, open Admin > Billing and move the billing clock forward".into(),
    );
    lines.push("  to watch renewals, a failed card and its recovery.".into());
    lines.push(String::new());
    lines.push(format!(
        "  Platform operator page  http://localhost:{port}/"
    ));
    lines.push(format!(
        "    operator token        {}",
        state.cfg.operator_token.as_deref().unwrap_or("")
    ));
    lines.push(String::new());
    lines.push(
        "  If your browser will not open *.localhost addresses, add them to your hosts".into(),
    );
    lines.push(
        "  file (127.0.0.1 pulse.localhost stillwater.localhost lantern.localhost), or use".into(),
    );
    lines.push(format!(
        "  the dev header:  curl -H 'X-Studio-Tenant: pulse' http://localhost:{port}/api/branding"
    ));
    lines.push(String::new());
    lines
        .push("  Press Ctrl-C to stop. Demo data is deleted the next time the demo starts.".into());
    Ok(DemoInfo { lines })
}
