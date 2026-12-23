//! Shared test harness: a real app (real router, real SQLite file, real
//! local media store) driven in-process, with two seeded tenants whose every
//! field and file carries a distinct canary string.
#![allow(dead_code)]

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use studio::config::Config;
use studio::db::{BrandingPatch, ImportDoc, Role, TenantDb, VideoPatch};
use studio::ids::{TenantId, now};
use studio::media::store::{HlsPath, MediaKey};
use studio::media::token::hash_token;
use studio::state::AppState;
use tower::ServiceExt;

pub const BASE: &str = "studio.test";
pub const OPERATOR_TOKEN: &str = "test-operator-token-0123456789abcdef";
pub const PASSWORD: &str = "correct horse battery staple";

pub struct Harness {
    pub state: AppState,
    pub app: Router,
    pub dir: tempfile::TempDir,
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
    /// Headers and body as one searchable string.
    pub fn everything(&self) -> String {
        let mut s = String::new();
        for (k, v) in &self.headers {
            s.push_str(k.as_str());
            s.push_str(": ");
            s.push_str(&String::from_utf8_lossy(v.as_bytes()));
            s.push('\n');
        }
        s.push_str(&self.text());
        s
    }
    pub fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default()
    }
}

/// A signed-in browser: the session cookie and its CSRF token.
#[derive(Clone, Debug, Default)]
pub struct Login {
    pub cookie: String,
    pub csrf: String,
}

#[derive(Default, Clone)]
pub struct Req {
    pub method: Option<Method>,
    pub host: String,
    pub uri: String,
    pub login: Option<Login>,
    pub json: Option<String>,
    pub raw: Option<(Vec<u8>, &'static str)>,
    pub headers: Vec<(String, String)>,
}

pub fn test_config(dir: &std::path::Path) -> Config {
    Config {
        base_domain: BASE.into(),
        dev_mode: false,
        secure_cookies: true,
        data_dir: dir.to_path_buf(),
        operator_token: Some(OPERATOR_TOKEN.into()),
        auth_rate_max: 1_000_000,
        argon2_m_kib: 8,
        argon2_t: 1,
        x264_preset: "ultrafast".into(),
        payments: studio::billing::payments::PaymentsChoice::Test,
        billing_clock_control: true,
        ..Config::default()
    }
}

impl Harness {
    pub async fn new() -> Harness {
        Self::with(|_| {}).await
    }

    pub async fn with(tweak: impl FnOnce(&mut Config)) -> Harness {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = test_config(dir.path());
        tweak(&mut cfg);
        let state = AppState::open(cfg).await.expect("state");
        let app = studio::routes::app(state.clone());
        Harness { state, app, dir }
    }

    pub async fn send(&self, r: Req) -> Resp {
        let method = r.method.clone().unwrap_or(Method::GET);
        let mut b = Request::builder().method(method.clone()).uri(&r.uri);
        if !r.host.is_empty() {
            b = b.header("host", &r.host);
        }
        if let Some(l) = &r.login {
            b = b.header("cookie", &l.cookie);
            if !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS) {
                b = b.header("x-csrf-token", &l.csrf);
            }
        }
        for (k, v) in &r.headers {
            b = b.header(k, v);
        }
        let body = if let Some(j) = r.json {
            b = b.header("content-type", "application/json");
            Body::from(j)
        } else if let Some((bytes, ctype)) = r.raw {
            b = b.header("content-type", ctype);
            Body::from(bytes)
        } else {
            Body::empty()
        };
        let req = match b.body(body) {
            Ok(r) => r,
            Err(e) => panic!("bad test request {}: {e}", r.uri),
        };
        let res = self.app.clone().oneshot(req).await.expect("infallible");
        let (parts, body) = res.into_parts();
        let body = axum::body::to_bytes(body, 64 * 1024 * 1024)
            .await
            .unwrap_or_default()
            .to_vec();
        Resp {
            status: parts.status,
            headers: parts.headers,
            body,
        }
    }

    pub async fn get(&self, host: &str, uri: &str, login: Option<&Login>) -> Resp {
        self.send(Req {
            host: host.into(),
            uri: uri.into(),
            login: login.cloned(),
            ..Default::default()
        })
        .await
    }

    pub async fn json(
        &self,
        method: Method,
        host: &str,
        uri: &str,
        login: Option<&Login>,
        body: serde_json::Value,
    ) -> Resp {
        self.send(Req {
            method: Some(method),
            host: host.into(),
            uri: uri.into(),
            login: login.cloned(),
            json: Some(body.to_string()),
            ..Default::default()
        })
        .await
    }

    /// Sign in over HTTP, exactly as a browser would.
    pub async fn login(&self, host: &str, email: &str, password: &str) -> Option<Login> {
        let r = self
            .json(
                Method::POST,
                host,
                "/api/auth/login",
                None,
                serde_json::json!({ "email": email, "password": password }),
            )
            .await;
        if r.status != StatusCode::OK {
            return None;
        }
        let set = r.header("set-cookie");
        let cookie = set.split(';').next()?.to_string();
        Some(Login {
            cookie,
            csrf: r.json()["csrf"].as_str()?.to_string(),
        })
    }

    /// Mint a session straight in the database (fast path for the sweeps;
    /// equivalent to a successful login).
    pub async fn session_for(&self, tenant: &TenantId, user_id: &str) -> Login {
        let token = studio::ids::new_secret_token();
        let csrf = studio::ids::new_secret_token();
        self.state
            .db
            .tenant(tenant)
            .create_session(user_id, &hash_token(tenant, &token), &csrf, 3600)
            .await
            .expect("session");
        Login {
            cookie: format!("__Host-studio_session={token}"),
            csrf,
        }
    }

    /// Restart: everything in memory is gone, the files are opened again.
    pub async fn restart(self) -> Harness {
        let Harness { state, app, dir } = self;
        let cfg = state.cfg.clone();
        drop(app);
        state.db.close().await;
        drop(state);
        let state = AppState::open(cfg).await.expect("state");
        let app = studio::routes::app(state.clone());
        Harness { state, app, dir }
    }

    pub fn operator(&self) -> Vec<(String, String)> {
        vec![("authorization".into(), format!("Bearer {OPERATOR_TOKEN}"))]
    }
}

/// Everything known about one seeded tenant.
pub struct Fixture {
    pub tag: &'static str,
    pub id: TenantId,
    pub slug: String,
    pub host: String,
    pub db: TenantDb,
    pub owner_id: String,
    pub owner_email: String,
    pub member_id: String,
    pub member_email: String,
    /// A member with no subscription.
    pub guest_id: String,
    pub guest_email: String,
    /// Published, packaged, paid.
    pub video_paid: String,
    /// Published, packaged, free.
    pub video_free: String,
    /// Draft with no media.
    pub video_draft: String,
    pub collection: String,
    pub plan: String,
    pub subscription: String,
    pub job: String,
    /// Set by [`seed_billing`]: a member with a paid subscription, a rental,
    /// a refund and a payout behind them, and the plan they are on.
    pub billed_id: String,
    pub billed_plan: String,
    /// Prices that occur nowhere else, as they appear in JSON. They end up in
    /// invoices, charges, ledger totals and payouts.
    pub amounts: Vec<String>,
    /// Set by `moving::seed_move`: moves, their digests, held things. The
    /// first is applied, the third is open.
    pub moves: Vec<String>,
}

impl Fixture {
    /// Every server-generated id of this tenant.
    pub fn ids(&self) -> Vec<String> {
        vec![
            self.id.as_str().to_string(),
            self.owner_id.clone(),
            self.member_id.clone(),
            self.guest_id.clone(),
            self.video_paid.clone(),
            self.video_free.clone(),
            self.video_draft.clone(),
            self.collection.clone(),
            self.plan.clone(),
            self.subscription.clone(),
            self.job.clone(),
            self.billed_id.clone(),
            self.billed_plan.clone(),
        ]
        .into_iter()
        .chain(self.amounts.clone())
        .chain(self.moves.clone())
        .filter(|s| !s.is_empty())
        .collect()
    }
}

/// Canary for tenant `tag` (e.g. "AAA"), class and field. Classes:
/// `PUB` = the look, public on the tenant's own host by design;
/// `CAT` = the live catalogue (members, or anyone when the tenant is public);
/// `ADM` = staff-only data (drafts, member list, plans' source ids, files).
pub fn canary(tag: &str, class: &str, field: &str) -> String {
    format!("CANARY{tag}_{class}_{field}")
}

pub async fn put_fake_hls(h: &Harness, tenant: &TenantId, video: &str, tag: &str, class: &str) {
    for (path, body) in [
        (
            "master.m3u8",
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nv0/index.m3u8\n",
        ),
        (
            "v0/index.m3u8",
            "#EXTM3U\n#EXT-X-MAP:URI=\"init_0.mp4\"\n#EXTINF:4,\nseg_00000.m4s\n#EXT-X-ENDLIST\n",
        ),
        ("v0/init_0.mp4", "INIT"),
        ("v0/seg_00000.m4s", "SEGMENT-0123456789"),
    ] {
        let key = MediaKey::hls(tenant, video, &HlsPath::parse(path).unwrap()).unwrap();
        let content = format!(
            "{body}# {}\n",
            canary(
                tag,
                class,
                &format!("FILE_{}", path.replace(['/', '.'], "_"))
            )
        );
        h.state
            .store
            .put_bytes(&key, content.as_bytes())
            .await
            .unwrap();
    }
    let mut thumb = vec![0xff, 0xd8, 0xff, 0xe0];
    thumb.extend_from_slice(canary(tag, class, "FILE_thumb").as_bytes());
    h.state
        .store
        .put_bytes(&MediaKey::thumb(tenant, video).unwrap(), &thumb)
        .await
        .unwrap();
    h.state
        .store
        .put_bytes(
            &MediaKey::source(tenant, video).unwrap(),
            canary(tag, "ADM", "FILE_source").as_bytes(),
        )
        .await
        .unwrap();
    h.state
        .db
        .tenant(tenant)
        .mark_packaged(video, 120, 4096, "360p", true)
        .await
        .unwrap();
}

/// Seed one tenant with canaries in every field and file.
pub async fn seed_tenant(
    h: &Harness,
    slug: &str,
    tag: &'static str,
    visibility: &str,
    signup: &str,
) -> Fixture {
    let c = |class: &str, field: &str| canary(tag, class, field);
    let rec = h
        .state
        .db
        .platform()
        .create_tenant(slug, &c("PUB", "name"))
        .await
        .unwrap();
    let db = h.state.db.tenant(&rec.id);
    let low = tag.to_lowercase();
    let patch = BrandingPatch {
        tagline: Some(c("PUB", "tagline")),
        terms_url: Some(format!("https://example.test/{}", c("PUB", "terms"))),
        privacy_url: Some(format!("https://example.test/{}", c("PUB", "privacy"))),
        support_email: Some(format!("{}@example.test", c("PUB", "support"))),
        catalogue_visibility: Some(visibility.into()),
        signup_mode: Some(signup.into()),
        ..Default::default()
    };
    let b = studio::branding::apply_patch(db.branding().await.unwrap(), &patch)
        .ok()
        .unwrap();
    db.update_branding(&b).await.unwrap();
    let mut logo = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    logo.extend_from_slice(c("PUB", "FILE_logo").as_bytes());
    h.state
        .store
        .put_bytes(&MediaKey::logo(&rec.id).unwrap(), &logo)
        .await
        .unwrap();
    db.set_logo_mime(Some("image/png")).await.unwrap();

    let hash = h.state.hasher.hash(PASSWORD).await;
    let owner_email = format!("{}@{low}.test", c("ADM", "owner"));
    let member_email = format!("{}@{low}.test", c("ADM", "member"));
    let guest_email = format!("{}@{low}.test", c("ADM", "guest"));
    let owner = db
        .create_user(
            &owner_email,
            &c("ADM", "ownername"),
            Role::Owner,
            Some(&hash),
        )
        .await
        .unwrap();
    let member = db
        .create_user(
            &member_email,
            &c("ADM", "membername"),
            Role::Member,
            Some(&hash),
        )
        .await
        .unwrap();
    let guest = db
        .create_user(
            &guest_email,
            &c("ADM", "guestname"),
            Role::Member,
            Some(&hash),
        )
        .await
        .unwrap();

    let paid = db
        .create_video(&c("CAT", "paidtitle"), &c("CAT", "paiddesc"), false)
        .await
        .unwrap();
    let free = db
        .create_video(&c("CAT", "freetitle"), &c("CAT", "freedesc"), true)
        .await
        .unwrap();
    let draft = db
        .create_video(&c("ADM", "drafttitle"), &c("ADM", "draftdesc"), false)
        .await
        .unwrap();
    for (v, class) in [(&paid, "CAT"), (&free, "CAT")] {
        db.update_video(
            &v.id,
            &VideoPatch {
                state: Some("published".into()),
                tags: Some(vec![format!("canary{low} cat tag")]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        put_fake_hls(h, &rec.id, &v.id, tag, class).await;
    }
    db.set_tags(&draft.id, &[format!("canary{low} adm tag")])
        .await
        .unwrap();
    let job = db.enqueue_package(&draft.id).await.unwrap();
    // The queued job is left for nobody: mark it finished so no worker cares.
    db.finish_job(&job, Some(&c("ADM", "joberror")))
        .await
        .unwrap();
    db.set_media_status(&draft.id, "none").await.unwrap();

    let col = db
        .create_collection(
            &c("CAT", "collection"),
            &c("CAT", "collectiondesc"),
            "series",
        )
        .await
        .unwrap();
    db.set_collection_items(&col.id, &[paid.id.clone(), free.id.clone()])
        .await
        .unwrap();
    db.update_collection(
        &col.id,
        &studio::db::CollectionPatch {
            state: Some("published".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let plan = db
        .create_plan(&c("CAT", "plan"), 900, "USD", "month")
        .await
        .unwrap();
    let sub = db
        .set_subscription(&member.id, &plan.id, "active", Some(now() + 86_400))
        .await
        .unwrap()
        .unwrap();
    db.grant_rental(&guest.id, &paid.id, now() - 10)
        .await
        .unwrap(); // expired
    db.save_progress(&member.id, &paid.id, 7).await.unwrap();
    db.add_usage(1234, 56, 7).await.unwrap();

    // Imported rows too, so `source_id`s exist to be probed.
    let doc: ImportDoc = serde_json::from_value(serde_json::json!({
        "videos": [{ "source_id": c("ADM", "src_video"), "title": c("ADM", "importedtitle") }],
        "plans": [{ "source_id": c("ADM", "src_plan"), "name": c("CAT", "importedplan"), "price_cents": 500 }],
        "members": [{ "source_id": c("ADM", "src_member"), "email": format!("{}@{low}.test", c("ADM", "imported")) }],
        "subscriptions": [{ "source_id": c("ADM", "src_sub"), "member_source_id": c("ADM", "src_member"),
                            "plan_source_id": c("ADM", "src_plan"), "next_renewal_at": now() + 86_400 }],
    }))
    .unwrap();
    db.import(&doc).await.unwrap();

    Fixture {
        tag,
        host: format!("{slug}.{BASE}"),
        slug: slug.into(),
        db,
        id: rec.id,
        owner_id: owner.id,
        owner_email,
        member_id: member.id,
        member_email,
        guest_id: guest.id,
        guest_email,
        video_paid: paid.id,
        video_free: free.id,
        video_draft: draft.id,
        collection: col.id,
        plan: plan.id,
        subscription: sub.id,
        job,
        billed_id: String::new(),
        billed_plan: String::new(),
        amounts: Vec::new(),
        moves: Vec::new(),
    }
}

/// Give a tenant real billing history with canaries in it: the payment token,
/// the request keys, the plan's name, and amounts found nowhere else.
pub async fn seed_billing(h: &Harness, f: &mut Fixture) {
    use studio::billing::What;
    let (price, rent) = match f.tag {
        "AAA" => (4_440_222, 3_330_888),
        _ => (5_550_333, 6_660_999),
    };
    let low = f.tag.to_lowercase();
    let user =
        f.db.create_user(
            &format!("{}@{low}.test", canary(f.tag, "ADM", "billed")),
            &canary(f.tag, "ADM", "billedname"),
            Role::Member,
            None,
        )
        .await
        .unwrap();
    let plan =
        f.db.create_plan(&canary(f.tag, "CAT", "billedplan"), price, "USD", "month")
            .await
            .unwrap();
    let usd = studio_billing::Currency::Usd;
    f.db.set_offer(&f.video_paid, Some(2 * 86_400), true, Some(rent), usd)
        .await
        .unwrap();
    let token = canary(f.tag, "ADM", "cardtoken");
    h.state
        .billing
        .test_payments()
        .unwrap()
        .sim(&f.id)
        .unwrap()
        .lock()
        .unwrap()
        .register_card(&token, studio_billing::SimCard::good());
    let offer = f.db.offers_for(&f.video_paid).await.unwrap()[0]
        .spec()
        .unwrap();
    let me = || user.id.clone();
    for (i, what) in [
        What::SetCard { user: me(), token },
        What::Subscribe {
            user: me(),
            plan: studio::db::plan_spec(&plan).unwrap(),
            trial_days: None,
            coupon: None,
        },
        What::Buy {
            user: me(),
            offer,
            once: true,
        },
        What::Refund {
            user: me(),
            charge: 0,
            amount: Some(77),
        },
        What::Payout,
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("{}-{i}", canary(f.tag, "ADM", "requestkey"));
        h.state.billing.run(&f.db, &key, what).await.unwrap();
    }
    let w = f.db.billing_payouts().await.unwrap();
    f.billed_id = user.id;
    f.billed_plan = plan.id;
    f.amounts = vec![price.to_string(), rent.to_string(), w[0].1.to_string()];
}

/// Add one more published, packaged, paid video to a seeded tenant.
pub async fn add_live_video(h: &Harness, f: &Fixture, field: &str, free: bool) -> String {
    let v =
        f.db.create_video(&canary(f.tag, "CAT", field), "", free)
            .await
            .unwrap();
    f.db.update_video(
        &v.id,
        &VideoPatch {
            state: Some("published".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    put_fake_hls(h, &f.id, &v.id, f.tag, "CAT").await;
    v.id
}

/// Hash of every file under a tenant's storage prefix (path -> content).
pub fn tenant_files(h: &Harness, tenant: &TenantId) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<String, Vec<u8>>,
    ) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    out.insert(
                        p.strip_prefix(root).unwrap().to_string_lossy().into_owned(),
                        std::fs::read(&p).unwrap_or_default(),
                    );
                }
            }
        }
    }
    let root = h.dir.path().join("media").join("t").join(tenant.as_str());
    let mut out = std::collections::BTreeMap::new();
    walk(&root, &root, &mut out);
    // The export waiting to be applied.
    let moves = h.dir.path().join("moves").join(tenant.as_str());
    walk(&moves, &moves, &mut out);
    // What the payment provider was asked to do for this tenant.
    let sim = format!("test-payments/{}.jsonl", tenant.as_str());
    if let Ok(log) = std::fs::read(h.dir.path().join(&sim)) {
        out.insert(sim, log);
    }
    out
}

pub fn have_ffmpeg() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
