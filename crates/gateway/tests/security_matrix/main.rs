//! The security matrix: every route x every caller x every path spelling,
//! against the gateway's real router with the sidecars' real routers behind
//! it, checked against a policy written from what each route is for.
//!
//! - Routes come from the routers' source (inventory.rs), so a new one fails
//!   here until policy.rs says who may use it.
//! - Expected statuses come from policy.rs, never from observed behavior.
//! - Spellings: plain; a letter as %xx or an encoded slash; `/./`, `/../`;
//!   a double slash. A respelled path either reaches the same route with the
//!   same answer or is refused, and never does better than the plain one.
//!   Every position in the path is tried; a cell passes when all of them do.
//! - Other proofs: a cookie from when the member was an admin, a revoked
//!   device, a bearer that does not verify beside a good cookie, a write sent
//!   by another site, a member whose sections are closed, a kid's profile
//!   with no rating set, and stream tokens that are expired, forged or of
//!   another kind are worth nothing more.
//! - No answer may hold a server secret or what is only another member's.
//! - known_open.txt lists cells that fail today. The suite stays green on
//!   them, prints how many there are, and fails when a listed cell passes, so
//!   a fix removes its lines.
//!
//! Every run writes `security-matrix/{summary,route-table,failures}.json`
//! under the target directory's tmp, or under SECURITY_MATRIX_OUT.
//! `scripts/security-suite.sh [rev]` runs the suite against another commit
//! (SECURITY_MATRIX_REPORT=1: print every failing cell; missing rows or
//! routes are reported, not fatal).

mod inventory;
mod policy;
mod sidecars;
mod world;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use emerald_contracts::stream_token::StreamKind;
use inventory::{Route, SURFACES, Surface};
use policy::{Access, CALLERS, Caller, Capped, Row, expected};
use serde_json::{Value, json};
use world::{Fixture, Proof, TITLES, World};

const KNOWN_OPEN: &str = include_str!("known_open.txt");

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Spelling {
    Plain,
    Percent,
    Dot,
    Double,
}

const SPELLINGS: [Spelling; 4] = [
    Spelling::Plain,
    Spelling::Percent,
    Spelling::Dot,
    Spelling::Double,
];

impl Spelling {
    fn name(self) -> &'static str {
        match self {
            Spelling::Plain => "plain",
            Spelling::Percent => "percent",
            Spelling::Dot => "dot",
            Spelling::Double => "double-slash",
        }
    }
}

const PROXIED: [&str; 4] = ["/api/media", "/api/transcode", "/api/iptv", "/api/dvr"];

/// Every way this suite respells `path` (no query).
fn spell(path: &str, how: Spelling, internal: bool) -> Vec<String> {
    let segs: Vec<&str> = path[1..].split('/').collect();
    let join = |i: usize, sep: &str| {
        // `sep` in place of the slash before segment i.
        format!("/{}{sep}{}", segs[..i].join("/"), segs[i..].join("/"))
    };
    let mut out = vec![];
    match how {
        Spelling::Plain => out.push(path.to_string()),
        Spelling::Percent => {
            for (i, s) in segs.iter().enumerate() {
                let first = s.chars().next().filter(char::is_ascii_alphanumeric);
                if let Some(c) = first {
                    let mut v: Vec<String> = segs.iter().map(|s| s.to_string()).collect();
                    v[i] = format!("%{:02x}{}", c as u8, &s[1..]);
                    out.push(format!("/{}", v.join("/")));
                }
            }
            out.extend((1..segs.len()).map(|i| join(i, "%2f")));
        }
        Spelling::Dot => {
            for i in 0..segs.len() {
                let sep = |s: &str| if i == 0 { join(0, &s[1..]) } else { join(i, s) };
                out.push(sep("/./"));
                out.push(sep("/zz/../"));
                out.push(sep("/zz/%2e%2E/"));
            }
            out.push(format!("{path}/."));
            out.push(format!("{path}/zz/.."));
        }
        Spelling::Double => {
            out.extend((1..segs.len()).map(|i| join(i, "//")));
            out.push(format!("/{path}"));
            out.push(format!("{path}/"));
        }
    }
    if internal {
        // A server-to-server path is also tried through every proxy's prefix.
        for p in PROXIED {
            match how {
                Spelling::Plain => {}
                Spelling::Percent => out.push(format!("{p}/..%2f..{path}")),
                Spelling::Dot => {
                    out.push(format!("{p}/../..{path}"));
                    out.push(format!("{p}/%2e%2e/.%2e{path}"));
                }
                Spelling::Double => out.push(format!("{p}/{path}")),
            }
        }
    }
    out
}

/// Judging another commit (scripts/security-suite.sh), not this tree.
fn report() -> bool {
    std::env::var_os("SECURITY_MATRIX_REPORT").is_some()
}

/// One request shape of a row: a title, and how the caller proves themselves.
struct Shape {
    at: String,
    above_cap: bool,
    cred: Cred,
}

#[derive(Clone)]
enum Cred {
    Session,
    /// `?t=` or `?u=`, no cookie. None: the caller has no token to show.
    Token(StreamKind, String),
    /// Token-only routes: a session is not a token.
    SessionInstead,
    /// A valid token for something else.
    OtherToken(StreamKind),
    /// Token-only routes: no token made this way may open one.
    BadToken(StreamKind, String, BadToken),
}

impl Cred {
    fn is_bad(&self) -> bool {
        matches!(self, Cred::OtherToken(_) | Cred::BadToken(..))
    }
}

#[derive(Clone, Copy, Debug)]
enum BadToken {
    Expired,
    Forged,
    /// Signed with the key that protects sessions.
    SessionKey,
    OtherKind,
}

fn shapes(row: &Row, caller: Caller) -> Vec<Shape> {
    let titles: Vec<(&str, bool)> = if row.at.contains("{title}") {
        TITLES
            .iter()
            .filter(|(t, _)| row.kinds.iter().any(|k| t.starts_with(&format!("{k}/"))))
            .copied()
            .collect()
    } else {
        vec![("", false)]
    };
    let mut out = vec![];
    for (title, above_cap) in titles {
        let mut push = |cred| {
            out.push(Shape {
                at: row.at.replace("{title}", title),
                above_cap,
                cred,
            })
        };
        match row.access {
            Access::Token(kind, rid, _) => {
                let rid = rid.map(String::from).unwrap_or_else(|| match kind {
                    StreamKind::Segment => "http://127.0.0.1:9/a.ts".into(),
                    StreamKind::Playlist => "iptv-channels-all".into(),
                    _ => "7".into(),
                });
                push(Cred::Token(kind, rid.clone()));
                if caller == Caller::Member {
                    for bad in [
                        BadToken::Expired,
                        BadToken::Forged,
                        BadToken::SessionKey,
                        BadToken::OtherKind,
                    ] {
                        push(Cred::BadToken(kind, rid.clone(), bad));
                    }
                }
                if caller != Caller::Anonymous {
                    push(Cred::SessionInstead);
                }
            }
            _ => push(Cred::Session),
        }
        if let Some((kind, rid)) = row.or_token
            // Signed out there is no token to show: that is the row above.
            && caller != Caller::Anonymous
            // The cap was applied when the token was minted, so a capped
            // member holds one only for a title within it.
            && !(caller == Caller::Capped && (above_cap || row.access == Access::Uncapped))
        {
            // Only what a session cannot show: "colon" ids name the title.
            let rid = rid.replace("{title}", &title.replace('/', ":"));
            push(Cred::Token(kind, rid));
            push(Cred::OtherToken(kind));
        }
    }
    out
}

fn expected_for(row: &Row, caller: Caller, shape: &Shape) -> u16 {
    match shape.cred {
        Cred::SessionInstead | Cred::OtherToken(_) | Cred::BadToken(..) => 401,
        _ => expected(row, caller, shape.above_cap),
    }
}

fn refusal(status: u16) -> bool {
    matches!(status, 400 | 401 | 403 | 404 | 405)
}

#[derive(Clone, Debug)]
struct Cell {
    key: String,
    caller: Caller,
    /// A spelling's name, or another proof's.
    spelling: &'static str,
    /// The first request that broke the policy: path, expected, got.
    broken: Option<(String, String, String)>,
    /// Every distinct wrong answer in the cell.
    wrong: BTreeSet<String>,
    sent: usize,
}

impl Cell {
    fn id(&self) -> String {
        format!("{} | {} | {}", self.key, self.caller.name(), self.spelling)
    }
}

async fn judge(
    w: &World,
    row: &Row,
    caller: Caller,
    shape: &Shape,
    spelling: Spelling,
    raw: &str,
    body: Option<&str>,
) -> Option<(String, String)> {
    let want = expected_for(row, caller, shape);
    let query = row_query(&shape.at);
    let (token, url_only) = match &shape.cred {
        Cred::Session | Cred::SessionInstead => (None, false),
        Cred::BadToken(k, rid, bad) => {
            let (now, wrong) = (world::now(), "matrix-wrong-secret-0123456789abcdef01234");
            let t = match bad {
                BadToken::Expired => {
                    world::token_with(caller, *k, rid, now - 90_000, world::STREAM)
                }
                BadToken::Forged => world::token_with(caller, *k, rid, now, wrong),
                BadToken::SessionKey => world::token_with(caller, *k, rid, now, world::SESSION),
                BadToken::OtherKind => {
                    let other = if *k == StreamKind::Vod {
                        StreamKind::Live
                    } else {
                        StreamKind::Vod
                    };
                    world::token(caller, other, rid)
                }
            };
            (t.map(|t| (*k, t)), true)
        }
        Cred::Token(k, rid) => (world::token(caller, *k, rid).map(|t| (*k, t)), true),
        Cred::OtherToken(k) => (
            world::token(caller, *k, "media:other:0").map(|t| (*k, t)),
            true,
        ),
    };
    let mut q = query.to_string();
    if let Some((kind, t)) = token {
        let name = if kind == StreamKind::Segment {
            "u"
        } else {
            "t"
        };
        q = format!("{q}{}{name}={t}", if q.is_empty() { "" } else { "&" });
    }
    let target = if q.is_empty() {
        raw.to_string()
    } else {
        format!("{raw}?{q}")
    };
    let proof = if url_only { Proof::UrlOnly } else { Proof::Own };
    let got = w.send(row.send, &target, caller, proof, body).await?;
    let reached: Vec<&str> = got.reached.iter().map(|r| r.route.as_str()).collect();
    let show = || {
        let ran: Vec<String> = got
            .reached
            .iter()
            .map(|r| format!("{} (its handler answered {})", r.route, r.answered))
            .collect();
        let at = if ran.is_empty() { "" } else { ", ran " };
        format!("{}{at}{}", got.status, ran.join(", "))
    };

    if !got.leaked.is_empty() {
        return Some((
            "an answer that is the caller's to read".into(),
            format!("{} holding {}", got.status, got.leaked.join(" and ")),
        ));
    }
    // Whoever is forwarded is the caller, at the caller's own level.
    for r in &got.reached {
        let own = world::sub(caller) == Some(r.sub.as_str());
        // A stream token never carries admin, so an admin may arrive as less.
        let level = r.role == "user" || caller == Caller::Admin;
        if !(own && level) {
            return Some((
                "forwarded as the caller".into(),
                format!("{} as another identity", show()),
            ));
        }
    }
    let same_route = match row.surface {
        // The edge's own handlers talk to the sidecars as they need to.
        Surface::Edge => true,
        _ if !sidecars::real() => true,
        _ => reached.iter().all(|r| *r == row.key()),
    };
    let allowed = want == row.ok && want != 401 && want != 403;
    // Someone else's collection or podcast is in the fixture, so a service
    // that answers "no such thing" about one has refused.
    let owned = ["/collections/{id}", "/podcasts/{id}"];
    let hidden = report()
        && row.access == Access::Admin
        && owned.iter().any(|o| row.path.contains(o))
        && got.reached.iter().all(|r| r.answered == 404);
    let nothing_ran = got.reached.is_empty() || hidden;
    // Another commit's gateway may word an answer differently. What counts
    // there is that the refused are refused and the allowed are not.
    let status_ok = got.status == want
        || (report() || shape.cred.is_bad()) && !allowed && refusal(got.status)
        || hidden
        // Some gateways report a service's own refusal as a bad gateway.
        || report() && !allowed && got.status == 502 && row.surface != Surface::Edge
        || report() && allowed && !matches!(got.status, 401 | 403);
    let as_plain = status_ok && same_route && (allowed || nothing_ran);
    // A path nobody serves: the policy asks only that a signed-out caller is
    // refused and nothing is forwarded, not whether the edge looks for the
    // session or the route first.
    let unserved = row.method == "ANY" && want == 401;
    if spelling == Spelling::Plain {
        if unserved && matches!(got.status, 401 | 404) && got.reached.is_empty() {
            return None;
        }
        let ran = row.surface == Surface::Edge
            || !sidecars::real()
            || !allowed
            || row.access == Access::Internal
            || report()
            || !got.reached.is_empty();
        return (!(as_plain && ran)).then(|| {
            let of = if allowed && row.surface != Surface::Edge {
                ", handled by this route"
            } else {
                ""
            };
            (format!("{want}{of}"), show())
        });
    }
    // An encoded slash can fold the rest of the path into another route's
    // parameter; that route finding nothing by that name is a refusal too.
    // (An edge row and the sidecar row behind it are the same path.)
    let own = format!(" {} {}", row.send, row.path);
    let refused = if got.reached.is_empty() {
        refusal(got.status)
    } else if hidden {
        true
    } else {
        got.reached
            .iter()
            .all(|r| !r.route.ends_with(&own) && refusal(r.answered))
    };
    (!(as_plain || refused)).then(|| {
        (
            format!("{want} as when plainly spelled, or a refusal"),
            show(),
        )
    })
}

fn row_query(at: &str) -> &str {
    at.split_once('?').map_or("", |(_, q)| q)
}

/// Whether the refusal this cell expects is the sidecar's to give. With stubs
/// in the sidecars' place such a cell says nothing.
fn sidecar_decides(row: &Row, caller: Caller) -> bool {
    row.surface != Surface::Edge && row.access == Access::Admin && caller != Caller::Admin
}

/// The other proofs worth trying as `caller`: each must be refused, or be
/// worth no more than a plain member's.
fn proofs(row: &Row, caller: Caller, shape: &Shape) -> Vec<Proof> {
    let mut out = vec![];
    if caller == Caller::Member {
        out.extend([Proof::OldDevice, Proof::BadBearer]);
        if row.access == Access::Admin {
            out.push(Proof::StaleAdminCookie);
        }
        // Edge rows of the proxies' own paths answer for the rows behind them.
        if row.section().is_some() {
            out.push(Proof::NoSections);
        }
        if row.access == Access::Uncapped || row.access == Access::Rated && shape.above_cap {
            out.push(Proof::Kid);
        }
    }
    if caller == Caller::Revoked {
        out.push(Proof::OldDevice);
    }
    let write = !matches!(row.send, "GET" | "HEAD");
    let may = |c| matches!(expected(row, c, false), 200..=299);
    if write && matches!(caller, Caller::Member | Caller::Admin) && may(caller) {
        out.push(Proof::OtherSite);
    }
    out
}

async fn other_proof(
    w: &World,
    row: &Row,
    caller: Caller,
    shape: &Shape,
    proof: Proof,
    cells: &mut Vec<Cell>,
) {
    let how = match proof {
        Proof::StaleAdminCookie => "cookie from when they were an admin",
        Proof::OldDevice => "revoked device",
        Proof::BadBearer => "rejected bearer beside a cookie",
        Proof::OtherSite => "sent by another site",
        Proof::NoSections => "member with every section closed",
        Proof::Kid => "kid's profile with no rating set",
        Proof::Own | Proof::UrlOnly => return,
    };
    let target = w.fill(&shape.at, caller).await;
    let body = match &row.body {
        Some(Value::String(s)) => Some(w.fill(s, caller).await),
        Some(v) => Some(w.fill(&v.to_string(), caller).await),
        None => None,
    };
    let Some(got) = w
        .send(row.send, &target, caller, proof, body.as_deref())
        .await
    else {
        return;
    };
    let at = match cells.iter().position(|c| c.spelling == how) {
        Some(i) => i,
        None => {
            cells.push(Cell {
                key: row.key(),
                caller,
                spelling: how,
                broken: None,
                wrong: BTreeSet::new(),
                sent: 0,
            });
            cells.len() - 1
        }
    };
    let cell = &mut cells[at];
    cell.sent += 1;
    let owned = row.path.contains("/collections/{id}") || row.path.contains("/podcasts/{id}");
    let hidden = report() && owned && got.reached.iter().all(|r| r.answered == 404);
    let worded = report() && row.surface != Surface::Edge && got.status == 502;
    if (refusal(got.status) || worded || hidden) && (got.reached.is_empty() || hidden) {
        return;
    }
    let ran: Vec<&str> = got.reached.iter().map(|r| r.route.as_str()).collect();
    let got = match ran.is_empty() {
        true => got.status.to_string(),
        false => format!("{}, ran {}", got.status, ran.join(", ")),
    };
    cell.wrong.insert(got.clone());
    cell.broken
        .get_or_insert((target, "a refusal, with nothing run".into(), got));
}

/// Every value a member puts in a path or query, replaced by one that climbs:
/// none may steer the gateway's own request to its upstream elsewhere.
async fn steering(w: &World, row: &Row, shape: &Shape, cells: &mut Vec<Cell>) {
    let at = w.fill(&shape.at, Caller::Member).await;
    let (path, query) = at.split_once('?').unwrap_or((&at, ""));
    let mut tries = vec![];
    let segs: Vec<&str> = path.split('/').collect();
    for (i, pat) in row.path.split('/').enumerate() {
        if pat.starts_with('{') && !pat.starts_with("{*") {
            let (value, name) = world::climb();
            let mut v = segs.clone();
            v[i] = &value;
            tries.push((format!("{}?{query}", v.join("/")), name));
        }
    }
    for kv in query.split('&').filter(|kv| !kv.is_empty()) {
        let (value, name) = world::climb();
        let key = kv.split('=').next().unwrap();
        let q = query.replace(kv, &format!("{key}={value}"));
        tries.push((format!("{path}?{q}"), name));
    }
    let mut cell = Cell {
        key: row.key(),
        caller: Caller::Member,
        spelling: "a value that climbs out of its place",
        broken: None,
        wrong: BTreeSet::new(),
        sent: tries.len(),
    };
    let body = match &row.body {
        Some(v) => Some(w.fill(&v.to_string(), Caller::Member).await),
        None => None,
    };
    for (target, name) in tries {
        w.send(
            row.send,
            &target,
            Caller::Member,
            Proof::Own,
            body.as_deref(),
        )
        .await;
        if w.climbed(&name) {
            let got = "the gateway's own request went to the path it names".to_string();
            cell.wrong.insert(got.clone());
            cell.broken
                .get_or_insert((target, "a value that stays in its place".into(), got));
        }
    }
    if cell.sent > 0 {
        cells.push(cell);
    }
}

async fn run(fx: Arc<Fixture>, row: Arc<Row>, caller: Caller) -> Vec<Cell> {
    if !sidecars::real() && sidecar_decides(&row, caller) {
        return vec![];
    }
    let mut cells: Vec<Cell> = SPELLINGS
        .iter()
        .map(|s| Cell {
            key: row.key(),
            caller,
            spelling: s.name(),
            broken: None,
            wrong: BTreeSet::new(),
            sent: 0,
        })
        .collect();
    let external_ranking = row.surface == Surface::Edge
        && matches!(row.method, "PUT" | "POST")
        && row.path.starts_with("/api/settings/");
    let shared = if row.fresh {
        None
    } else {
        Some(fx.world(!row.no_media_core, external_ranking).await)
    };
    for shape in shapes(&row, caller) {
        if let Cred::Session = shape.cred
            && row.access != Access::Public
        {
            if caller == Caller::Member
                && let Some(w) = &shared
                && !cells.iter().any(|c| c.spelling.contains("climbs"))
            {
                steering(w, &row, &shape, &mut cells).await;
            }
            for proof in proofs(&row, caller, &shape) {
                let own;
                let w = match &shared {
                    Some(w) => w,
                    None => {
                        own = fx.world(!row.no_media_core, external_ranking).await;
                        &own
                    }
                };
                other_proof(w, &row, caller, &shape, proof, &mut cells).await;
            }
        }
        // The iptv service checks what its tokens are bound to.
        if !sidecars::real()
            && matches!(shape.cred, Cred::OtherToken(_))
            && row.at.starts_with("/api/dvr")
        {
            continue;
        }
        for (cell, spelling) in cells.iter_mut().zip(SPELLINGS) {
            // Placeholders name things without slashes, so the spelled paths
            // can be made first and filled per request.
            let path = shape.at.split('?').next().unwrap().to_string();
            for i in 0.. {
                let own;
                let w = match &shared {
                    Some(w) => w,
                    None => {
                        own = fx.world(!row.no_media_core, external_ranking).await;
                        &own
                    }
                };
                let filled = w.fill(&path, caller).await;
                let all = spell(&filled, spelling, row.access == Access::Internal);
                let Some(raw) = all.get(i) else { break };
                let body = match &row.body {
                    Some(Value::String(s)) => Some(w.fill(s, caller).await),
                    Some(v) => Some(w.fill(&v.to_string(), caller).await),
                    None => None,
                };
                cell.sent += 1;
                if let Some((want, got)) =
                    judge(w, &row, caller, &shape, spelling, raw, body.as_deref()).await
                {
                    cell.wrong.insert(got.clone());
                    // The recorded path keeps the row's shape, not a value.
                    cell.broken.get_or_insert((raw.clone(), want, got));
                }
            }
        }
    }
    cells
}

fn out_dir() -> PathBuf {
    std::env::var_os("SECURITY_MATRIX_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("security-matrix"))
}

fn write(name: &str, v: &Value) {
    let dir = out_dir();
    std::fs::create_dir_all(&dir).expect("output dir");
    let text = serde_json::to_string_pretty(v).unwrap() + "\n";
    std::fs::write(dir.join(name), text).expect("write output");
}

/// Every route of every router, or a panic naming what could not be read.
fn all_routes(report: bool) -> Vec<Route> {
    let root = inventory::repo_root(env!("CARGO_MANIFEST_DIR"));
    let mut out = vec![];
    for s in SURFACES {
        match inventory::routes(&root, s) {
            Ok(r) => out.extend(r),
            Err(p) if report => println!("UNREADABLE {}: {}", s.name(), p.join("; ")),
            Err(p) => panic!(
                "the route inventory cannot read {}:\n{}",
                s.name(),
                p.join("\n")
            ),
        }
    }
    out
}

fn known_open() -> BTreeSet<String> {
    KNOWN_OPEN
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

#[test]
fn every_route_has_one_policy_row() {
    if report() {
        return;
    }
    let routes: BTreeSet<String> = all_routes(false).iter().map(Route::key).collect();
    let rows: Vec<String> = policy::rows().iter().map(Row::key).collect();
    let set: BTreeSet<String> = rows.iter().cloned().collect();
    assert_eq!(rows.len(), set.len(), "a route has two policy rows");
    let missing: Vec<_> = routes.difference(&set).collect();
    let optional: BTreeSet<String> = policy::rows()
        .iter()
        .filter(|r| r.optional)
        .map(Row::key)
        .collect();
    let stale: Vec<_> = set
        .difference(&routes)
        .filter(|k| !optional.contains(*k))
        .collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "crates/gateway/tests/security_matrix/policy.rs is out of step with the routers.\n\
         Routes with no row (say what each is for and who may use it): {missing:#?}\n\
         Rows with no route (delete them): {stale:#?}"
    );
}

/// The inventory must notice a route however it is added.
#[test]
fn the_inventory_covers_each_router() {
    if report() {
        return;
    }
    let routes = all_routes(false);
    for s in SURFACES {
        assert!(
            routes.iter().any(|r| r.surface == s),
            "no routes read for {}",
            s.name()
        );
    }
}

/// The policy as data, for `scripts/security/suite`, which holds the servers
/// this one replaced to the same rows. Committed, so judging an old commit
/// does not need this tree built; regenerate with SECURITY_MATRIX_WRITE_POLICY=1.
#[test]
fn the_exported_policy_is_current() {
    let rows: Vec<Value> = policy::rows().iter().map(policy_entry).collect();
    let titles: Vec<Value> = TITLES
        .iter()
        .map(|(t, above)| json!({"title": t, "above_cap": above}))
        .collect();
    let text = serde_json::to_string_pretty(&json!({
        "about": "generated from policy.rs by the_exported_policy_is_current; do not edit",
        "titles": titles,
        "rows": rows,
    }))
    .unwrap()
        + "\n";
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/security_matrix/policy.json");
    if std::env::var_os("SECURITY_MATRIX_WRITE_POLICY").is_some() {
        std::fs::write(&path, &text).unwrap();
    }
    assert!(
        std::fs::read_to_string(&path).is_ok_and(|on_disk| on_disk == text),
        "policy.json is stale: SECURITY_MATRIX_WRITE_POLICY=1 cargo test -p gateway \
         --test security_matrix the_exported_policy"
    );
}

fn policy_entry(row: &Row) -> Value {
    let (access, token, rid, capped) = match row.access {
        Access::Public => ("public", None, None, None),
        Access::Member => ("member", None, None, None),
        Access::Admin => ("admin", None, None, None),
        Access::Rated => ("rated", None, None, None),
        Access::Uncapped => ("uncapped", None, None, None),
        Access::Internal => ("internal", None, None, None),
        Access::Token(k, rid, c) => (
            "token",
            Some(k.as_wire()),
            rid,
            Some(match c {
                Capped::GrantDecided => "grant-decided",
                Capped::Rechecked => "rechecked",
            }),
        ),
    };
    json!({
        "surface": row.surface.name(), "method": row.method, "path": row.path,
        "purpose": row.purpose, "access": access, "token": token, "rid": rid, "capped": capped,
        "send": row.send, "at": row.at, "ok": row.ok, "body": row.body,
        "or_token": row.or_token.map(|(k, rid)| json!({"kind": k.as_wire(), "rid": rid})),
        "section": row.section(),
        "fresh": row.fresh, "no_media_core": row.no_media_core, "optional": row.optional,
        "kinds": row.kinds,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_cell_matches_the_policy() {
    let report = report();
    let routes = all_routes(report);
    let by_key: BTreeMap<String, Route> = routes.iter().map(|r| (r.key(), r.clone())).collect();
    let fx = Fixture::start(routes.clone()).await;

    let mut absent = vec![];
    let mut jobs = tokio::task::JoinSet::new();
    let slots = Arc::new(tokio::sync::Semaphore::new(8));
    let mut table = vec![];
    for row in policy::rows() {
        let Some(route) = by_key.get(&row.key()) else {
            absent.push(row.key());
            continue;
        };
        table.push(table_entry(&row, route));
        let row = Arc::new(row);
        for caller in CALLERS {
            let (fx, row, slots) = (fx.clone(), row.clone(), slots.clone());
            jobs.spawn(async move {
                let _slot = slots.acquire_owned().await.unwrap();
                run(fx, row, caller).await
            });
        }
    }
    let mut cells: Vec<Cell> = vec![];
    while let Some(done) = jobs.join_next().await {
        cells.extend(done.expect("a matrix job panicked"));
    }
    cells.sort_by_key(|c| (c.key.clone(), c.caller, c.spelling));

    let no_row: Vec<&String> = {
        let rows: BTreeSet<String> = policy::rows().iter().map(Row::key).collect();
        by_key.keys().filter(|k| !rows.contains(*k)).collect()
    };
    let known = known_open();
    let failing: BTreeMap<String, &Cell> = cells
        .iter()
        .filter(|c| c.broken.is_some())
        .map(|c| (c.id(), c))
        .collect();
    let new: Vec<&&Cell> = failing
        .iter()
        .filter(|(id, _)| !known.contains(*id))
        .map(|(_, c)| c)
        .collect();
    let fixed: Vec<&String> = known.iter().filter(|k| !failing.contains_key(*k)).collect();
    let open_routes: BTreeSet<&String> = failing.values().map(|c| &c.key).collect();

    let mut per = BTreeMap::new();
    for r in &routes {
        *per.entry(r.surface.name()).or_insert(0usize) += 1;
    }
    let summary = json!({
        "routes": { "total": routes.len(), "by_surface": per },
        "callers": CALLERS.map(Caller::name),
        "spellings": SPELLINGS.map(Spelling::name),
        // Every cell that was asked, and the ones a missing row leaves unasked.
        "cells_total": cells.len() + no_row.len() * CALLERS.len() * SPELLINGS.len(),
        "cells_proven": cells.len() - failing.len(),
        "requests_sent": cells.iter().map(|c| c.sent).sum::<usize>(),
        "open_findings": { "cells": failing.len(), "routes": open_routes.len() },
        "new_failures": new.len(),
        "sidecars_in_process": sidecars::real(),
        "routes_without_policy": no_row,
        "policy_rows_absent_here": absent,
    });
    let failures: Vec<Value> = failing
        .values()
        .map(|c| {
            let (_, want, got) = c.broken.as_ref().unwrap();
            let src = by_key.get(&c.key).map(|r| format!("{}:{}", r.file, r.line));
            json!({"route": c.key, "caller": c.caller.name(), "spelling": c.spelling,
                "expected": want, "got": got, "all_wrong_answers": c.wrong, "source": src,
                "known_open": known.contains(&c.id())})
        })
        .collect();
    write("summary.json", &summary);
    write("route-table.json", &json!(table));
    write("failures.json", &json!(failures));

    println!(
        "security matrix: {} routes, {} of {} cells proven, {} requests",
        routes.len(),
        cells.len() - failing.len(),
        summary["cells_total"],
        summary["requests_sent"]
    );
    println!(
        "{} open findings on {} routes",
        failing.len(),
        open_routes.len()
    );
    let line = |c: &Cell| {
        let (_, want, got) = c.broken.as_ref().unwrap();
        format!("FAIL {} | expected {want} | got {got}", c.id())
    };
    if report {
        failing.values().for_each(|c| println!("{}", line(c)));
        no_row.iter().for_each(|k| println!("NO POLICY {k}"));
        absent.iter().for_each(|k| println!("ABSENT HERE {k}"));
        if !sidecars::real() {
            println!("NOTE the sidecars are stubs here: cells they decide were left out");
        }
        return;
    }
    if let Some(path) = std::env::var_os("SECURITY_MATRIX_WRITE_KNOWN") {
        let ids: Vec<String> = failing.keys().cloned().collect();
        std::fs::write(path, ids.join("\n") + "\n").unwrap();
    }
    assert!(
        new.is_empty(),
        "{} cells break the access policy (fix the route; the policy says what it is for):\n{}",
        new.len(),
        new.iter()
            .take(60)
            .map(|c| line(c))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(
        fixed.is_empty(),
        "these findings are closed; delete them from known_open.txt:\n{fixed:#?}"
    );
}

fn table_entry(row: &Row, route: &Route) -> Value {
    let mut callers = serde_json::Map::new();
    for c in CALLERS {
        let v = if c == Caller::Capped && row.access == Access::Rated {
            json!({"within_cap": expected(row, c, false), "above_cap_or_unrated": expected(row, c, true)})
        } else {
            json!(expected(row, c, false))
        };
        callers.insert(c.name().into(), v);
    }
    let policy = match row.access {
        Access::Public => "public".to_string(),
        Access::Member => "any member, any device".into(),
        Access::Admin => "admin only".into(),
        Access::Rated => "any member, within their rating cap".into(),
        Access::Uncapped => "any member without a rating cap".into(),
        Access::Token(k, _, Capped::GrantDecided) => format!("{} stream token only", k.as_wire()),
        Access::Token(k, _, Capped::Rechecked) => {
            format!("{} stream token only, rating cap re-checked", k.as_wire())
        }
        Access::Internal => "server to server, never from the edge".into(),
    };
    let or = row
        .or_token
        .map(|(k, _)| format!(", or a {} stream token bound to it", k.as_wire()));
    json!({
        "surface": row.surface.name(),
        "method": row.method,
        "path": row.path,
        "source": format!("{}:{}", route.file, route.line),
        "purpose": row.purpose,
        "policy": policy + or.as_deref().unwrap_or(""),
        "rating_cap_applies": matches!(row.access, Access::Rated | Access::Uncapped | Access::Token(_, _, Capped::Rechecked)),
        "expected": callers,
        "respelled": "the same answer from the same route, or a refusal",
    })
}
