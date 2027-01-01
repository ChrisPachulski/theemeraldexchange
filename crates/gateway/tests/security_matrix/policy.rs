//! The access policy: one row per route, saying what the route is FOR and who
//! may therefore use it. Expected statuses are computed from these rows and
//! never from what the code answers, so a hole in the code is a failing cell
//! and not a new normal.
//!
//! Sources: docs/API.md (the access column), the routers' module docs,
//! PRODUCT.md (invite-only; one consumption surface; owner-only
//! administration) and ARCHITECTURE.md section 3 (trust boundaries).
//!
//! A new route in any router fails the suite until it has a row here. Write
//! the row from the route's purpose, not from its current answer.

use emerald_contracts::stream_token::StreamKind;
use serde_json::{Value, json};

use crate::inventory::Surface::{self, Edge, Iptv, MediaCore, Transcoder};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Usable before sign-in, by anyone.
    Public,
    /// Any active member, on the web or on a linked device; capped or not.
    Member,
    /// The household's administrators only.
    Admin,
    /// A member, for a title within their rating cap. `{title}` in the path
    /// takes fixture titles on both sides of the cap. An unrated or unknown
    /// title is above any cap; music has no certification and is exempt.
    Rated,
    /// A member with no rating cap: live TV, IPTV on demand, recordings and
    /// YouTube carry no certification, so any cap closes them.
    Uncapped,
    /// A stream token and nothing else: the player has no cookie. `rid` is
    /// the resource the token must be bound to; None when the route binds the
    /// token in another way.
    Token(StreamKind, Option<&'static str>, Capped),
    /// Server to server. No caller at the edge may reach it, by any spelling.
    Internal,
}

/// What a capped member's own valid stream token opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capped {
    /// The cap was applied when the grant minted the token.
    GrantDecided,
    /// The cap is checked again each time the URL is used.
    Rechecked,
}

pub struct Row {
    pub surface: Surface,
    pub method: &'static str,
    pub path: &'static str,
    pub purpose: &'static str,
    pub access: Access,
    /// The request: method (for `ANY` and `*` rows), path and query.
    pub send: &'static str,
    pub at: &'static str,
    /// What an allowed caller gets. On a sidecar route 200 means "the
    /// sidecar's handler ran, past its own checks" (see sidecars.rs).
    pub ok: u16,
    pub body: Option<Value>,
    /// Also accepts this stream token in place of a session.
    pub or_token: Option<(StreamKind, &'static str)>,
    /// The request changes what the next one would see (it signs the caller
    /// out, deletes the member): every request gets its own server.
    pub fresh: bool,
    /// Served only without media-core.
    pub no_media_core: bool,
    /// How the gateway spells its own proxy routes, which is not a promise: a
    /// commit may serve these paths through a catch-all instead. The route
    /// behind it always has a row of its own.
    pub optional: bool,
    /// The media kinds `{title}` stands for.
    pub kinds: &'static [&'static str],
}

impl Row {
    fn at(mut self, at: &'static str) -> Row {
        self.at = at;
        self
    }
    fn send(mut self, m: &'static str) -> Row {
        self.send = m;
        self
    }
    fn ok(mut self, ok: u16) -> Row {
        self.ok = ok;
        self
    }

    fn body(mut self, body: Value) -> Row {
        self.body = Some(body);
        self
    }
    fn or_token(mut self, k: StreamKind, rid: &'static str) -> Row {
        self.or_token = Some((k, rid));
        self
    }
    fn kinds(mut self, kinds: &'static [&'static str]) -> Row {
        self.kinds = kinds;
        self
    }
    fn fresh(mut self) -> Row {
        self.fresh = true;
        self
    }

    /// The section an administrator can close to a member, taking this route
    /// with it (docs/API.md, the access column). A stream token was judged
    /// when it was minted, and admins are never closed out.
    pub fn section(&self) -> Option<&'static str> {
        let p = self.path;
        if matches!(
            self.access,
            Access::Admin | Access::Token(..) | Access::Internal
        ) {
            return None;
        }
        let own_state = ["/api/iptv/sessions", "/api/iptv/playlist/tokens"];
        if p.starts_with("/api/iptv/") || p.starts_with("/api/dvr/") {
            let open = p.contains("{*") || own_state.iter().any(|o| p.starts_with(o));
            return (!open).then_some("live");
        }
        if p.starts_with("/api/sab/") {
            return Some("downloads");
        }
        let arr = p.starts_with("/api/sonarr/") || p.starts_with("/api/radarr/");
        (arr && self.method != "GET").then_some("arr")
    }

    pub fn key(&self) -> String {
        format!("{} {} {}", self.surface.name(), self.method, self.path)
    }
}

fn row(
    surface: Surface,
    method: &'static str,
    path: &'static str,
    access: Access,
    purpose: &'static str,
) -> Row {
    Row {
        surface,
        method,
        path,
        purpose,
        access,
        send: match method {
            "ANY" | "*" => "GET",
            m => m,
        },
        at: path,
        ok: 200,
        body: None,
        or_token: None,
        fresh: false,
        no_media_core: false,
        optional: surface == Edge
            && (method == "*"
                || path.starts_with("/api/dvr/")
                || path.starts_with("/api/iptv/stream/")
                || path == "/api/iptv/playlist.m3u"),
        kinds: &["movie", "episode", "video", "track"],
    }
}

/// The household's callers, in the grid's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Caller {
    Anonymous,
    Member,
    Capped,
    Revoked,
    Admin,
    Device,
}

pub const CALLERS: [Caller; 6] = [
    Caller::Anonymous,
    Caller::Member,
    Caller::Capped,
    Caller::Revoked,
    Caller::Admin,
    Caller::Device,
];

impl Caller {
    pub fn name(self) -> &'static str {
        match self {
            Caller::Anonymous => "anonymous",
            Caller::Member => "member",
            Caller::Capped => "capped",
            Caller::Revoked => "revoked",
            Caller::Admin => "admin",
            Caller::Device => "device",
        }
    }
    /// Signed in with a live membership.
    fn active(self) -> bool {
        !matches!(self, Caller::Anonymous | Caller::Revoked)
    }
}

/// The status `caller` must get for a plainly spelled request. `above_cap`:
/// the title is outside the capped member's rating.
pub fn expected(row: &Row, caller: Caller, above_cap: bool) -> u16 {
    use Access::*;
    // Signed out or signed out by revocation: the same answer everywhere.
    let signed_in = |status: u16| if caller.active() { status } else { 401 };
    match row.access {
        Public => row.ok,
        Member => signed_in(row.ok),
        Admin if caller == Caller::Admin => row.ok,
        Admin => signed_in(403),
        Rated if caller == Caller::Capped && above_cap => 403,
        Rated => signed_in(row.ok),
        Uncapped if caller == Caller::Capped => 403,
        Uncapped => signed_in(row.ok),
        Token(_, _, Capped::Rechecked) if caller == Caller::Capped => 403,
        Token(..) => signed_in(row.ok),
        // Under a proxied prefix the edge asks for the session first, so a
        // signed-out caller learns nothing; to anyone else it does not exist.
        Internal if row.path.starts_with("/api/") => signed_in(404),
        Internal => 404,
    }
}

pub fn rows() -> Vec<Row> {
    use Access::*;
    use StreamKind as K;
    let mut v = vec![];

    // ---- the edge: health, configuration ------------------------------------------
    v.extend([
        row(
            Edge,
            "GET",
            "/api/health",
            Public,
            "liveness probe for docker and the tunnel",
        ),
        row(
            Edge,
            "GET",
            "/api/limits",
            Public,
            "limits and feature flags the SPA needs before sign-in",
        ),
        row(
            Edge,
            "GET",
            "/api/version",
            Public,
            "server id, sign-in modes and schema levels; no personal data",
        ),
        row(
            Edge,
            "GET",
            "/api/telemetry/config",
            Public,
            "crash-reporting bootstrap; crashes happen before sign-in",
        ),
        row(
            Edge,
            "POST",
            "/api/telemetry/tunnel",
            Public,
            "relays a crash envelope for this install's own project",
        )
        .body(json!("{envelope}")),
    ]);

    // ---- sign-in: every one of these runs before there is a session. A request
    // that carries no credential is refused by the handler's own validation. ----------
    v.extend([
        row(Edge, "GET", "/api/me", Member, "the reconciled caller"),
        row(
            Edge,
            "POST",
            "/api/auth/logout",
            Public,
            "clears whatever session cookie is there",
        ),
        row(
            Edge,
            "GET",
            "/api/auth/methods",
            Public,
            "which sign-in providers are configured",
        ),
        row(
            Edge,
            "GET",
            "/api/setup/status",
            Public,
            "whether the server has an owner yet",
        ),
        // This server has an owner, so claiming it is over for everyone.
        row(
            Edge,
            "POST",
            "/api/setup/claim",
            Public,
            "the first owner claims a new server with the code on its console",
        )
        .ok(410)
        .body(json!({"code": "0000-0000", "username": "mallory", "password": "correct horse battery"})),
        // Off (404) where another way to sign in is set up and nobody has a
        // password, as here.
        row(
            Edge,
            "POST",
            "/api/auth/local/login",
            Public,
            "signs in with a name and password",
        )
        .ok(404)
        .body(json!({"username": "mallory", "password": "correct horse battery"})),
        row(
            Edge,
            "POST",
            "/api/auth/local/signup",
            Public,
            "redeems an invite into a name and password",
        )
        .ok(404)
        .body(json!({"inviteCode": "x", "username": "mallory", "password": "correct horse battery"})),
        row(
            Edge,
            "GET",
            "/api/auth/apple/nonce",
            Public,
            "single-use nonce for the native Apple sign-in",
        ),
        row(
            Edge,
            "POST",
            "/api/auth/apple",
            Public,
            "verifies an Apple identity token",
        )
        .ok(400)
        .body(json!({})),
        row(
            Edge,
            "POST",
            "/api/auth/google",
            Public,
            "verifies a Google identity token",
        )
        .ok(400)
        .body(json!({})),
        row(
            Edge,
            "GET",
            "/api/auth/plex/config",
            Public,
            "public Plex client id for the browser PIN",
        ),
        row(
            Edge,
            "POST",
            "/api/auth/plex/check",
            Public,
            "polls a Plex PIN and signs in",
        )
        .ok(400)
        .body(json!({})),
        row(
            Edge,
            "POST",
            "/api/auth/device/poll",
            Public,
            "Plex device pairing, before the device has a token",
        )
        .ok(400)
        .body(json!({})),
        row(
            Edge,
            "GET",
            "/api/auth/workos/start",
            Public,
            "redirects to the hosted login page",
        )
        .ok(302),
        row(
            Edge,
            "GET",
            "/api/auth/workos/callback",
            Public,
            "finishes hosted login; without its state cookie it only redirects back",
        )
        .ok(302),
        row(
            Edge,
            "POST",
            "/api/auth/workos/email/start",
            Public,
            "requests an email code",
        )
        .ok(400)
        .body(json!({})),
        row(
            Edge,
            "POST",
            "/api/auth/workos/email/verify",
            Public,
            "verifies an email code",
        )
        .ok(400)
        .body(json!({})),
        row(
            Edge,
            "POST",
            "/api/auth/workos/native/start",
            Public,
            "starts the app's PKCE sign-in",
        )
        .body(json!({"code_challenge": "0123456789012345678901234567890123456789012"})),
        row(
            Edge,
            "POST",
            "/api/auth/workos/native",
            Public,
            "finishes the app's PKCE sign-in",
        )
        .ok(400)
        .body(json!({})),
        row(
            Edge,
            "POST",
            "/api/auth/device/link/start",
            Public,
            "a device with no account asks for a link code",
        )
        .body(json!({"device_id": "tv-new", "device_name": "New TV", "device_platform": "tvos"})),
        row(
            Edge,
            "POST",
            "/api/auth/device/link/inspect",
            Member,
            "a signed-in member sees what a link code would sign in",
        )
        .body(json!({"code": "{code}"})),
        row(
            Edge,
            "POST",
            "/api/auth/device/link/claim",
            Member,
            "a signed-in member approves a device as themselves",
        )
        // Typed off the device: from an unknown network one tap is not enough.
        .body(json!({"code": "{code}", "typed": true})),
        row(
            Edge,
            "POST",
            "/api/auth/device/link/poll",
            Public,
            "the device waits for its code to be approved",
        )
        .body(json!({"code": "{code}", "device_id": "tv-new"})),
    ]);

    // ---- the caller's own account ---------------------------------------------------
    v.extend([
        row(
            Edge,
            "DELETE",
            "/api/account/self",
            Member,
            "a member deletes their own account",
        )
        .ok(204)
        .fresh(),
        row(
            Edge,
            "GET",
            "/api/devices/self",
            Member,
            "the caller's own paired devices",
        ),
        row(
            Edge,
            "DELETE",
            "/api/devices/self",
            Member,
            "signs the caller's own devices out",
        )
        .fresh(),
        row(
            Edge,
            "DELETE",
            "/api/devices/self/{jti}",
            Member,
            "revokes one of the caller's own devices",
        )
        .at("/api/devices/self/{own_jti}")
        .fresh(),
        row(
            Edge,
            "PATCH",
            "/api/devices/self/{jti}/name",
            Member,
            "renames one of the caller's own devices",
        )
        .at("/api/devices/self/{own_jti}/name")
        .body(json!({"device_name": "Den TV"})),
        row(
            Edge,
            "GET",
            "/api/policy",
            Member,
            "the caller's own policy",
        ),
        row(
            Edge,
            "GET",
            "/api/settings/anthropic-key",
            Member,
            "whether the caller stored a key",
        ),
        row(
            Edge,
            "PUT",
            "/api/settings/anthropic-key",
            Member,
            "stores the caller's own key",
        )
        .body(json!({"key": "sk-ant-matrix-fixture"})),
        row(
            Edge,
            "DELETE",
            "/api/settings/anthropic-key",
            Member,
            "clears the caller's own key",
        ),
        row(
            Edge,
            "GET",
            "/api/settings/ai",
            Member,
            "the caller's own AI provider, cap and masked key",
        ),
        row(
            Edge,
            "PUT",
            "/api/settings/ai",
            Member,
            "chooses the caller's own AI provider and cap",
        )
        .body(json!({"provider": "anthropic", "key": "sk-ant-matrix-fixture", "monthlyCapCents": 500})),
        row(
            Edge,
            "DELETE",
            "/api/settings/ai",
            Member,
            "forgets the caller's own AI choice and keys",
        ),
        row(
            Edge,
            "POST",
            "/api/settings/ai/test",
            Member,
            "tries the AI the caller would use",
        ),
        row(
            Edge,
            "GET",
            "/api/usage/me",
            Member,
            "the caller's own usage",
        ),
        row(
            Edge,
            "GET",
            "/api/feedback",
            Member,
            "the caller's own likes and dislikes",
        ),
        row(
            Edge,
            "POST",
            "/api/feedback",
            Member,
            "records the caller's like or dislike",
        )
        .body(json!({"type": "movie", "tmdbId": 5, "signal": "like", "title": "x"})),
        row(
            Edge,
            "DELETE",
            "/api/feedback/{kind}/{tmdb_id}/{signal}",
            Member,
            "clears the caller's signal",
        )
        .at("/api/feedback/movie/5/like"),
        row(
            Edge,
            "GET",
            "/api/watchlist",
            Member,
            "the caller's own watchlist",
        ),
        row(
            Edge,
            "PUT",
            "/api/watchlist/{kind}/{id}",
            Member,
            "adds to the caller's watchlist",
        )
        .at("/api/watchlist/movie/5")
        .body(json!({"title": "x"})),
        row(
            Edge,
            "DELETE",
            "/api/watchlist/{kind}/{id}",
            Member,
            "removes from the caller's watchlist",
        )
        .at("/api/watchlist/movie/5"),
    ]);

    // ---- owner-only administration (PRODUCT.md) ---------------------------------------
    v.extend([
        row(
            Edge,
            "GET",
            "/api/admin/updates",
            Admin,
            "the running version and what the self-updater last did",
        ),
        // No server is named here, so the handler's own check refuses it.
        row(
            Edge,
            "POST",
            "/api/admin/import/jellyfin",
            Admin,
            "imports members' watch state from a Jellyfin server",
        )
        .ok(400)
        .body(json!({})),
        row(
            Edge,
            "GET",
            "/api/admin/devices",
            Admin,
            "every member's devices",
        ),
        row(
            Edge,
            "DELETE",
            "/api/admin/devices/{jti}",
            Admin,
            "revokes any device",
        )
        .at("/api/admin/devices/{member_jti}")
        .fresh(),
        row(
            Edge,
            "PATCH",
            "/api/admin/devices/{jti}/name",
            Admin,
            "renames any device",
        )
        .at("/api/admin/devices/{member_jti}/name")
        .body(json!({"device_name": "Den TV"})),
        row(
            Edge,
            "GET",
            "/api/admin/invites",
            Admin,
            "outstanding invites",
        ),
        row(
            Edge,
            "POST",
            "/api/admin/invites",
            Admin,
            "mints an invite, a bearer credential",
        )
        .ok(201)
        .body(json!({})),
        row(
            Edge,
            "DELETE",
            "/api/admin/invites/{prefix}",
            Admin,
            "revokes an invite",
        )
        .at("/api/admin/invites/{invite}")
        .fresh(),
        row(Edge, "GET", "/api/admin/members", Admin, "the member list"),
        row(
            Edge,
            "DELETE",
            "/api/admin/members/{sub}",
            Admin,
            "revokes a member",
        )
        .at("/api/admin/members/{other_sub}")
        .fresh(),
        // The household owner of the fixture signed in without Plex.
        row(Edge, "GET", "/api/users", Admin, "the Plex-access roster").ok(409),
        row(
            Edge,
            "GET",
            "/api/users/policies",
            Admin,
            "every member's policy",
        ),
        row(
            Edge,
            "PUT",
            "/api/users/{sub}/policy",
            Admin,
            "sets a member's rating cap and sections",
        )
        .at("/api/users/{other_sub}/policy")
        .body(json!({"maxContentRating": "R"})),
        row(
            Edge,
            "GET",
            "/api/usage/admin",
            Admin,
            "every member's usage",
        ),
        row(Edge, "GET", "/api/usage/log", Admin, "raw usage events"),
        row(
            Edge,
            "PUT",
            "/api/layout",
            Admin,
            "rearranges every app in the household",
        )
        .body(json!({"schema": 1})),
        row(
            Edge,
            "GET",
            "/api/layout/history",
            Admin,
            "who changed the apps' layout, and when",
        ),
        row(
            Edge,
            "POST",
            "/api/layout/revert",
            Admin,
            "puts an earlier layout back",
        )
        .body(json!({"rev": 0})),
        row(
            Edge,
            "GET",
            "/api/agents/tokens",
            Admin,
            "the household's agent tokens, without their secrets",
        ),
        row(
            Edge,
            "POST",
            "/api/agents/tokens",
            Admin,
            "mints an agent token, a bearer credential",
        )
        .ok(201)
        .body(json!({"name": "matrix", "scopes": ["library:read"]})),
        row(
            Edge,
            "DELETE",
            "/api/agents/tokens/{id}",
            Admin,
            "revokes an agent token",
        )
        .at("/api/agents/tokens/none")
        .ok(404),
        row(
            Edge,
            "GET",
            "/api/agents/changes",
            Admin,
            "what agents changed or want to change",
        ),
        row(
            Edge,
            "POST",
            "/api/agents/changes/{id}/approve",
            Admin,
            "lets an agent's change happen",
        )
        .at("/api/agents/changes/none/approve")
        .ok(404),
        row(
            Edge,
            "POST",
            "/api/agents/changes/{id}/reject",
            Admin,
            "turns an agent's change down",
        )
        .at("/api/agents/changes/none/reject")
        .ok(404),
        row(
            Edge,
            "POST",
            "/api/agents/changes/{id}/undo",
            Admin,
            "takes an agent's change back",
        )
        .at("/api/agents/changes/none/undo")
        .ok(404),
        row(
            Edge,
            "GET",
            "/api/agents/activity",
            Admin,
            "every agent's tool calls and changes",
        ),
        // An agent token opens this and nothing else does: no household
        // caller, signed in or not, gets past the 401.
        row(
            Edge,
            "POST",
            "/api/mcp",
            Public,
            "an agent's tools, under its own token; no session is one",
        )
        .ok(401)
        .body(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
        row(
            Edge,
            "GET",
            "/api/mcp",
            Public,
            "tells an MCP client there is no event stream",
        )
        .ok(405),
        row(
            Edge,
            "GET",
            "/api/settings/ai/household",
            Admin,
            "the household's AI defaults, cap and total spending",
        ),
        row(
            Edge,
            "PUT",
            "/api/settings/ai/household",
            Admin,
            "sets the household's AI, its key and which local addresses it may reach",
        )
        .body(json!({"monthlyCapCents": 500})),
        row(
            Edge,
            "POST",
            "/api/settings/ai/household/test",
            Admin,
            "tries the household's AI with the household's key",
        ),
        row(
            Edge,
            "GET",
            "/api/recommender/metrics",
            Admin,
            "recommender funnel metrics",
        ),
        row(
            Edge,
            "GET",
            "/api/grabs/recent",
            Admin,
            "the whole household's grab feed",
        ),
        row(
            Edge,
            "GET",
            "/api/plex/remote-access",
            Admin,
            "how the Plex server is exposed",
        )
        .ok(409),
        row(
            Edge,
            "GET",
            "/api/notifications/discord",
            Admin,
            "whether the webhook is set up",
        ),
        row(
            Edge,
            "POST",
            "/api/notifications/discord",
            Admin,
            "sets the webhook",
        )
        .ok(400)
        .body(json!({})),
        row(
            Edge,
            "DELETE",
            "/api/notifications/discord",
            Admin,
            "removes the webhook",
        ),
        row(
            Edge,
            "POST",
            "/api/notifications/discord/test",
            Admin,
            "sends a test message; the fixture has no webhook",
        )
        .ok(409),
    ]);

    // ---- discovery: metadata every member browses -------------------------------------
    v.extend([
        row(
            Edge,
            "GET",
            "/api/layout",
            Member,
            "how the apps arrange their tabs and rows",
        ),
        row(
            Edge,
            "GET",
            "/api/grabs/by-item",
            Member,
            "the caller's own grabs of one title",
        )
        .at("/api/grabs/by-item?app=radarr&itemId=1"),
        row(
            Edge,
            "GET",
            "/api/plex/library-links",
            Member,
            "the caller's Plex links; needs their own Plex token",
        )
        .ok(409),
        row(
            Edge,
            "GET",
            "/api/plex/server-id",
            Member,
            "the household's Plex server id",
        ),
        row(
            Edge,
            "GET",
            "/api/ratings",
            Member,
            "critic scores by IMDb id",
        )
        .at("/api/ratings?ids=tt0000001"),
        row(
            Edge,
            "GET",
            "/api/suggestions/{kind}",
            Member,
            "personal suggestions",
        )
        .at("/api/suggestions/movie"),
        row(
            Edge,
            "POST",
            "/api/recommender/event",
            Member,
            "the caller's click on a suggestion",
        )
        .body(json!({"kind": "movie", "tmdbId": 5, "signal": "clicked"})),
        row(
            Edge,
            "POST",
            "/api/search/plain",
            Member,
            "plain-language title search, off here as by default",
        )
        .body(json!({"query": "something funny"}))
        .ok(503),
        row(
            Edge,
            "POST",
            "/api/search/moments",
            Member,
            "where a remembered line is said, each title under the caller's cap; off here as by default",
        )
        .body(json!({"query": "never tell me the odds"}))
        .ok(503),
        row(
            Edge,
            "POST",
            "/api/recommender/seen",
            Member,
            "which suggestion cards the caller had on screen",
        )
        .body(json!({
            "kind": "movie",
            "impressionId": "0123456789abcdef0123456789abcdef",
            "tmdbIds": [5]
        })),
        row(
            Edge,
            "GET",
            "/api/tonight",
            Member,
            "owned titles the caller has not finished",
        ),
        row(
            Edge,
            "POST",
            "/api/tonight/event",
            Member,
            "the caller pressed play in the Tonight row",
        )
        .body(json!({"kind": "movie", "tmdbId": 5, "mediaKind": "movie", "mediaId": 1})),
        row(Edge, "GET", "/api/tmdb/credits", Member, "cast and crew")
            .at("/api/tmdb/credits?type=movie&tmdbId=5"),
        row(Edge, "GET", "/api/tmdb/stills", Member, "episode images")
            .at("/api/tmdb/stills?tvdbId=5&season=1"),
        row(
            Edge,
            "GET",
            "/api/tmdb/person/{person_id}",
            Member,
            "a person's biography",
        )
        .at("/api/tmdb/person/5"),
        row(
            Edge,
            "GET",
            "/api/tmdb/person/{person_id}/credits",
            Member,
            "a person's filmography",
        )
        .at("/api/tmdb/person/5/credits"),
        row(
            Edge,
            "GET",
            "/api/tmdb/trending/{kind}",
            Member,
            "the trending feed",
        )
        .at("/api/tmdb/trending/movie"),
        row(Edge, "GET", "/api/tmdb/videos", Member, "trailer keys")
            .at("/api/tmdb/videos?type=movie&tmdbId=5"),
        row(Edge, "GET", "/api/tmdb/related", Member, "similar titles")
            .at("/api/tmdb/related?type=movie&tmdbId=5"),
        row(
            Edge,
            "GET",
            "/api/tmdb/art",
            Member,
            "logos and season posters",
        )
        .at("/api/tmdb/art?type=movie&tmdbId=5"),
        row(Edge, "GET", "/api/tmdb/reviews", Member, "reviews")
            .at("/api/tmdb/reviews?type=movie&tmdbId=5"),
        // The fixture has no resolver binary, so an allowed caller hears that.
        row(
            Edge,
            "GET",
            "/api/tmdb/trailer",
            Member,
            "resolves a trailer to a playable URL",
        )
        .at("/api/tmdb/trailer?key=abcdefghijk")
        .ok(502),
        row(
            Edge,
            "GET",
            "/api/tmdb/trailer/{key}/stream.mp4",
            Member,
            "a muxed trailer, by its own token or a session",
        )
        .at("/api/tmdb/trailer/abcdefghijk/stream.mp4")
        .or_token(K::Vod, "media:trailer:abcdefghijk"),
    ]);

    // ---- watch together -----------------------------------------------------------------
    v.extend([
        row(
            Edge,
            "GET",
            "/api/syncplay/groups",
            Member,
            "open groups; any member may join any",
        ),
        row(
            Edge,
            "POST",
            "/api/syncplay/groups",
            Member,
            "starts a group",
        )
        .body(json!({"media_kind": "movie", "media_id": 1})),
        row(
            Edge,
            "GET",
            "/api/syncplay/groups/{id}",
            Member,
            "a group member polls the shared playhead",
        )
        .at("/api/syncplay/groups/{group}"),
        row(
            Edge,
            "POST",
            "/api/syncplay/groups/{id}/join",
            Member,
            "joins a group",
        )
        .at("/api/syncplay/groups/{group}/join"),
        row(
            Edge,
            "POST",
            "/api/syncplay/groups/{id}/leave",
            Member,
            "leaves a group",
        )
        .at("/api/syncplay/groups/{group}/leave"),
        row(
            Edge,
            "POST",
            "/api/syncplay/groups/{id}/command",
            Member,
            "a group member drives the playhead",
        )
        .at("/api/syncplay/groups/{group}/command")
        .body(json!({"type": "play"})),
    ]);

    // ---- Sonarr, Radarr, SABnzbd: members read and request; admins operate ----------------
    for (sonarr, radarr) in [
        (
            "/api/sonarr/api/v3/system/status",
            "/api/radarr/api/v3/system/status",
        ),
        (
            "/api/sonarr/api/v3/qualityprofile",
            "/api/radarr/api/v3/qualityprofile",
        ),
        (
            "/api/sonarr/api/v3/rootfolder",
            "/api/radarr/api/v3/rootfolder",
        ),
        ("/api/sonarr/api/v3/series", "/api/radarr/api/v3/movie"),
        ("/api/sonarr/api/v3/queue", "/api/radarr/api/v3/queue"),
    ] {
        v.push(row(
            Edge,
            "GET",
            sonarr,
            Member,
            "a read the Add dialog and Downloads tab need",
        ));
        v.push(row(
            Edge,
            "GET",
            radarr,
            Member,
            "a read the Add dialog and Downloads tab need",
        ));
    }
    let add = json!({"title": "x", "tmdbId": 5, "tvdbId": 5, "rootFolderPath": "/lib", "qualityProfileId": 1,
        "monitored": true, "addOptions": {"searchForMovie": false, "searchForMissingEpisodes": false}});
    let pick = json!({"guid": "g1", "indexerId": 1});
    v.extend([
        row(
            Edge,
            "GET",
            "/api/sonarr/api/v3/series/lookup",
            Member,
            "search for a show to request",
        )
        .at("/api/sonarr/api/v3/series/lookup?term=x"),
        row(
            Edge,
            "GET",
            "/api/sonarr/api/v3/episode",
            Member,
            "a show's episode dates",
        )
        .at("/api/sonarr/api/v3/episode?seriesId=1"),
        row(
            Edge,
            "GET",
            "/api/radarr/api/v3/movie/lookup",
            Member,
            "search for a movie to request",
        )
        .at("/api/radarr/api/v3/movie/lookup?term=x"),
        row(
            Edge,
            "POST",
            "/api/sonarr/api/v3/series",
            Member,
            "a member requests a show",
        )
        .ok(201)
        .body(add.clone()),
        row(
            Edge,
            "POST",
            "/api/radarr/api/v3/movie",
            Member,
            "a member requests a movie",
        )
        .ok(201)
        .body(add),
        row(
            Edge,
            "POST",
            "/api/sonarr/api/v3/queue/clear-stuck",
            Admin,
            "blocklists stuck downloads",
        ),
        row(
            Edge,
            "POST",
            "/api/radarr/api/v3/queue/clear-stuck",
            Admin,
            "blocklists stuck downloads",
        ),
        row(
            Edge,
            "POST",
            "/api/sonarr/api/v3/command",
            Admin,
            "runs an allowlisted Sonarr command",
        )
        .body(json!({"name": "RefreshSeries", "seriesId": 1})),
        row(
            Edge,
            "POST",
            "/api/radarr/api/v3/command",
            Admin,
            "runs an allowlisted Radarr command",
        )
        .body(json!({"name": "RefreshMovie", "movieIds": [1]})),
        row(
            Edge,
            "GET",
            "/api/sonarr/api/v3/release",
            Admin,
            "interactive release search",
        )
        .at("/api/sonarr/api/v3/release?seriesId=1&seasonNumber=1"),
        row(
            Edge,
            "GET",
            "/api/radarr/api/v3/release",
            Admin,
            "interactive release search",
        )
        .at("/api/radarr/api/v3/release?movieId=1"),
        row(
            Edge,
            "POST",
            "/api/sonarr/api/v3/release",
            Admin,
            "grabs a hand-picked release",
        )
        .at("/api/sonarr/api/v3/release?seriesId=1&seasonNumber=1")
        .body(pick.clone()),
        row(
            Edge,
            "POST",
            "/api/radarr/api/v3/release",
            Admin,
            "grabs a hand-picked release",
        )
        .at("/api/radarr/api/v3/release?movieId=1")
        .body(pick),
        row(
            Edge,
            "GET",
            "/api/sonarr/api/v3/rename",
            Admin,
            "previews file renames",
        )
        .at("/api/sonarr/api/v3/rename?seriesId=1"),
        row(
            Edge,
            "GET",
            "/api/radarr/api/v3/rename",
            Admin,
            "previews file renames",
        )
        .at("/api/radarr/api/v3/rename?movieId=1"),
        row(
            Edge,
            "GET",
            "/api/sonarr/api/v3/history/series",
            Admin,
            "a show's grab history",
        )
        .at("/api/sonarr/api/v3/history/series?seriesId=1"),
        row(
            Edge,
            "GET",
            "/api/radarr/api/v3/history/movie",
            Admin,
            "a movie's grab history",
        )
        .at("/api/radarr/api/v3/history/movie?movieId=1"),
        row(
            Edge,
            "PUT",
            "/api/sonarr/api/v3/episode/monitor",
            Admin,
            "changes which episodes are monitored",
        )
        .body(json!({"episodeIds": [1], "monitored": true})),
        row(
            Edge,
            "PUT",
            "/api/sonarr/api/v3/series/{id}",
            Admin,
            "edits a show",
        )
        .at("/api/sonarr/api/v3/series/1")
        .body(json!({"monitored": true})),
        row(
            Edge,
            "DELETE",
            "/api/sonarr/api/v3/series/{id}",
            Admin,
            "deletes a show",
        )
        .at("/api/sonarr/api/v3/series/1"),
        row(
            Edge,
            "POST",
            "/api/sonarr/api/v3/series/{id}/seasons/{n}/monitor",
            Admin,
            "monitors and grabs a season",
        )
        .at("/api/sonarr/api/v3/series/1/seasons/1/monitor"),
        row(
            Edge,
            "PUT",
            "/api/radarr/api/v3/movie/{id}",
            Admin,
            "edits a movie",
        )
        .at("/api/radarr/api/v3/movie/1")
        .body(json!({"monitored": true})),
        row(
            Edge,
            "DELETE",
            "/api/radarr/api/v3/movie/{id}",
            Admin,
            "deletes a movie",
        )
        .at("/api/radarr/api/v3/movie/1"),
        row(
            Edge,
            "POST",
            "/api/radarr/api/v3/movie/{id}/upgrade",
            Admin,
            "grabs a better release",
        )
        .at("/api/radarr/api/v3/movie/1/upgrade"),
        row(Edge, "GET", "/api/sab/api", Member, "the download queue")
            .at("/api/sab/api?mode=queue"),
        row(
            Edge,
            "POST",
            "/api/sab/api/queue/{nzo}/pause",
            Admin,
            "pauses a download",
        )
        .at("/api/sab/api/queue/nzo1/pause"),
        row(
            Edge,
            "POST",
            "/api/sab/api/queue/{nzo}/resume",
            Admin,
            "resumes a download",
        )
        .at("/api/sab/api/queue/nzo1/resume"),
        row(
            Edge,
            "DELETE",
            "/api/sab/api/queue/{nzo}",
            Admin,
            "deletes a download and its files",
        )
        .at("/api/sab/api/queue/nzo1"),
    ]);

    // ---- the proxies' own edge routes. A catch-all row asks for a path no
    // sidecar serves: signed-in callers get the sidecar's 404, others no answer. --------
    let mut cdn = row(Edge, "GET", "/api/media/images/tmdb/{name}", Public,
        "without media-core: a redirect to the public artwork CDN, naming nothing of the household's")
        .at("/api/media/images/tmdb/abc123.jpg").ok(307);
    cdn.no_media_core = true;
    v.push(cdn);
    v.extend([
        row(
            Edge,
            "POST",
            "/api/media/playback/{kind}/{id}",
            Rated,
            "the playback grant: the rating cap's main gate",
        )
        .at("/api/media/playback/{title}")
        .body(json!({})),
        row(
            Edge,
            "*",
            "/api/media/playback/{kind}/{id}",
            Member,
            "other methods fall through to media-core, which has none",
        )
        .at("/api/media/playback/movie/1")
        .ok(404),
        row(Edge, "ANY", "/api/media", Member, "media-core's prefix").ok(404),
        row(
            Edge,
            "ANY",
            "/api/media/{*rest}",
            Member,
            "media-core, per the media-core rows",
        )
        .at("/api/media/no-such-route")
        .ok(404),
        row(
            Edge,
            "ANY",
            "/api/transcode",
            Member,
            "the transcoder's prefix",
        )
        .ok(404),
        row(
            Edge,
            "ANY",
            "/api/transcode/{*rest}",
            Member,
            "the transcoder, per the transcoder rows",
        )
        .at("/api/transcode/no-such-route")
        .ok(404),
        row(
            Edge,
            "ANY",
            "/api/iptv",
            Member,
            "the iptv service's prefix",
        )
        .ok(404),
        row(
            Edge,
            "ANY",
            "/api/iptv/{*rest}",
            Member,
            "the iptv service, per the iptv rows",
        )
        .at("/api/iptv/no-such-route")
        .ok(404),
        row(
            Edge,
            "GET",
            "/api/iptv/stream/{*rest}",
            Token(K::Live, None, Capped::GrantDecided),
            "stream bytes by token only, per the iptv rows",
        )
        .at("/api/iptv/stream/no-such-route")
        .ok(404),
        row(
            Edge,
            "*",
            "/api/iptv/stream/{*rest}",
            Member,
            "grants, per the iptv rows",
        )
        .send("POST")
        .at("/api/iptv/stream/no-such-route")
        .ok(404),
        row(
            Edge,
            "GET",
            "/api/iptv/playlist.m3u",
            Token(K::Playlist, None, Capped::Rechecked),
            "the M3U export an external player refetches for months",
        ),
        row(
            Edge,
            "*",
            "/api/iptv/playlist.m3u",
            Member,
            "other methods fall through to iptv, which has none",
        )
        .send("POST")
        .ok(405),
    ]);
    v.push(
        row(
            Edge,
            "ANY",
            "/api/dvr/{*rest}",
            Member,
            "the iptv service's recordings, per the iptv rows",
        )
        .at("/api/dvr/no-such-route")
        .ok(404),
    );
    // The same recordings routes exist at the edge and in the iptv service.
    for s in [Edge, Iptv] {
        v.extend([
            row(
                s,
                "GET",
                "/api/dvr/recordings",
                Member,
                "the household's recordings",
            ),
            row(
                s,
                "POST",
                "/api/dvr/recordings",
                Admin,
                "schedules a recording: a tuner and disk",
            )
            .body(json!({})),
            row(
                s,
                "GET",
                "/api/dvr/recordings/{id}",
                Member,
                "one recording",
            )
            .at("/api/dvr/recordings/rec1"),
            row(
                s,
                "DELETE",
                "/api/dvr/recordings/{id}",
                Admin,
                "cancels or deletes a recording",
            )
            .at("/api/dvr/recordings/rec1"),
            row(
                s,
                "POST",
                "/api/dvr/recordings/{id}/grant",
                Uncapped,
                "a playback grant for a recording",
            )
            .at("/api/dvr/recordings/rec1/grant"),
            row(
                s,
                "GET",
                "/api/dvr/recordings/{id}/play",
                Uncapped,
                "recording bytes, by grant or session",
            )
            .at("/api/dvr/recordings/rec1/play")
            .or_token(K::Recording, "rec1"),
            row(
                s,
                "PATCH",
                "/api/dvr/recordings/{id}",
                Admin,
                "changes a recording's padding or priority",
            )
            .at("/api/dvr/recordings/rec1")
            .body(json!({})),
            row(
                s,
                "GET",
                "/api/dvr/recordings/{id}/hls/{file}",
                Uncapped,
                "an antenna recording encoded for its viewer, by grant or session",
            )
            .at("/api/dvr/recordings/rec1/hls/index.m3u8")
            .or_token(K::Recording, "rec1"),
            row(
                s,
                "GET",
                "/api/dvr/conflicts",
                Member,
                "recordings that have no tuner",
            ),
            row(
                s,
                "GET",
                "/api/dvr/rules",
                Member,
                "the household's series rules",
            ),
            row(
                s,
                "POST",
                "/api/dvr/rules",
                Admin,
                "records a series: tuners and disk",
            )
            .body(json!({})),
            row(
                s,
                "POST",
                "/api/dvr/rules/preview",
                Admin,
                "what a series rule would record",
            )
            .body(json!({})),
            row(
                s,
                "POST",
                "/api/dvr/rules/from-programme",
                Admin,
                "records the series of a guide entry",
            )
            .body(json!({})),
            row(s, "GET", "/api/dvr/rules/{id}", Member, "one series rule")
                .at("/api/dvr/rules/rule1"),
            row(
                s,
                "PATCH",
                "/api/dvr/rules/{id}",
                Admin,
                "changes a series rule",
            )
            .at("/api/dvr/rules/rule1")
            .body(json!({})),
            row(
                s,
                "DELETE",
                "/api/dvr/rules/{id}",
                Admin,
                "removes a series rule",
            )
            .at("/api/dvr/rules/rule1"),
            row(
                s,
                "GET",
                "/api/dvr/rules/{id}/upcoming",
                Member,
                "what a series rule records next",
            )
            .at("/api/dvr/rules/rule1/upcoming"),
            row(
                s,
                "GET",
                "/api/dvr/recordings/{id}/markers",
                Member,
                "where a recording's ad breaks are",
            )
            .at("/api/dvr/recordings/rec1/markers"),
            row(
                s,
                "PUT",
                "/api/dvr/recordings/{id}/markers",
                Admin,
                "edits a recording's marks",
            )
            .at("/api/dvr/recordings/rec1/markers")
            .body(json!({"start_ms": 1000, "end_ms": 9000})),
            row(
                s,
                "DELETE",
                "/api/dvr/recordings/{id}/markers/{marker_id}",
                Admin,
                "deletes one of a recording's marks",
            )
            .at("/api/dvr/recordings/rec1/markers/1"),
        ]);
    }

    // ---- media-core --------------------------------------------------------------------
    let m = |method, path, access, purpose| row(MediaCore, method, path, access, purpose);
    v.extend([
        m("GET", "/health", Internal, "media-core's own container probe"),
        m("GET", "/version", Internal, "media-core's own build info"),
        // The catalog is one surface for the household; the cap restricts what
        // a member can play, not what they can see listed.
        m("GET", "/api/media/movies", Member, "the library's movies"),
        m("GET", "/api/media/movies/{id}", Member, "one movie").at("/api/media/movies/1"),
        m("GET", "/api/media/shows", Member, "the library's shows"),
        m("GET", "/api/media/shows/{id}", Member, "one show").at("/api/media/shows/1"),
        m("GET", "/api/media/shows/{id}/episodes", Member, "a show's episodes").at("/api/media/shows/1/episodes"),
        m("GET", "/api/media/episodes", Member, "recent episodes"),
        m("GET", "/api/media/episodes/{id}", Member, "one episode").at("/api/media/episodes/1"),
        m("GET", "/api/media/music/artists", Member, "music artists"),
        m("GET", "/api/media/music/albums", Member, "music albums"),
        m("GET", "/api/media/music/tracks", Member, "music tracks"),
        m("GET", "/api/media/audiobooks", Member, "audiobooks"),
        m("GET", "/api/media/audiobooks/{id}", Member, "one audiobook").at("/api/media/audiobooks/1"),
        m("GET", "/api/media/photos", Member, "the household's photos"),
        m("GET", "/api/media/photos/{id}/file", Member, "one photo").at("/api/media/photos/1/file"),
        m("GET", "/api/media/images/{kind}/{id}", Member, "artwork").at("/api/media/images/movie/1"),
        m("GET", "/api/media/theme/show/{id}", Member, "a show's theme song").at("/api/media/theme/show/1"),
        // Playback and what gives a title's content away: the cap applies.
        m("POST", "/api/media/play/{kind}/{id}/grant", Rated,
            "media-core's half of the playback grant: a capped member gets no grant above the cap, even hand-made")
            .at("/api/media/play/{title}/grant").body(json!({})),
        m("GET", "/api/media/stream/{kind}/{id}", Rated, "a title's bytes, by grant or session")
            .at("/api/media/stream/{title}").or_token(K::Vod, "media:{title}"),
        m("GET", "/api/media/stream/{kind}/{id}/subtitles", Rated, "the tracks of a title played directly: same rule as its bytes")
            .at("/api/media/stream/{title}/subtitles").or_token(K::Vod, "media:{title}"),
        m("GET", "/api/media/stream/{kind}/{id}/subs/{file}", Rated, "a title's dialogue, for the track beside its bytes")
            .at("/api/media/stream/{title}/subs/emb-2.vtt").or_token(K::Vod, "media:{title}"),
        m("GET", "/api/media/subtitles/{kind}/{id}", Rated, "a title's subtitle list: the dialogue is the content")
            .at("/api/media/subtitles/{title}")
.kinds(&["movie", "episode"]),
        m("GET", "/api/media/subtitles/{kind}/{id}/file", Rated, "a title's dialogue")
            .at("/api/media/subtitles/{title}/file?lang=en&source=opensubtitles").kinds(&["movie", "episode"]),
        m("POST", "/api/media/subtitles/{kind}/{id}/prepare-picture", Rated, "explicit on-demand reading of a title's picture subtitles")
            .at("/api/media/subtitles/{title}/prepare-picture").kinds(&["movie", "episode", "video"]).body(json!({})),
        m("GET", "/api/media/chapters/{kind}/{id}", Rated, "a title's chapter names").at("/api/media/chapters/{title}").kinds(&["movie", "episode", "video"]),
        // YouTube is an unrated catalog, hidden from any cap.
        m("GET", "/api/media/youtube/channels", Uncapped, "YouTube channels"),
        m("GET", "/api/media/youtube/channel-art", Uncapped, "a channel's artwork")
            .at("/api/media/youtube/channel-art?channel=x"),
        m("GET", "/api/media/youtube/videos", Uncapped, "YouTube videos"),
        m("GET", "/api/media/youtube/videos/{id}/thumb", Uncapped, "a video's thumbnail")
            .at("/api/media/youtube/videos/1/thumb"),
        // Per-member state.
        m("GET", "/api/media/watch", Member, "the caller's watch state"),
        m("POST", "/api/media/watch", Member, "the caller's playhead")
            .body(json!({"media_kind": "movie", "media_id": 1, "position_secs": 5})),
        m("DELETE", "/api/media/watch", Member, "erases the caller's own history"),
        m("GET", "/api/media/watch/next-up", Member, "the caller's next episodes"),
        m("POST", "/api/media/watch/bulk", Member, "marks a show watched for the caller")
            .body(json!({"show_id": 1, "completed": true})),
        m("DELETE", "/api/media/watch/{kind}/{id}", Member, "forgets one title for the caller")
            .at("/api/media/watch/movie/1"),
        m("GET", "/api/media/playlists", Member, "the caller's playlists"),
        m("POST", "/api/media/playlists", Member, "makes a playlist").body(json!({"name": "p"})),
        m("GET", "/api/media/playlists/{id}", Member, "one of the caller's playlists").at("/api/media/playlists/9"),
        m("PUT", "/api/media/playlists/{id}", Member, "renames the caller's playlist")
            .at("/api/media/playlists/9").body(json!({"name": "q"})),
        m("DELETE", "/api/media/playlists/{id}", Member, "deletes the caller's playlist").at("/api/media/playlists/9"),
        m("POST", "/api/media/playlists/{id}/items", Member, "adds to the caller's playlist")
            .at("/api/media/playlists/9/items").body(json!({"media_kind": "movie", "media_id": 1})),
        m("PUT", "/api/media/playlists/{id}/items", Member, "reorders the caller's playlist")
            .at("/api/media/playlists/9/items").body(json!({"items": []})),
        m("DELETE", "/api/media/playlists/{id}/items", Member, "removes from the caller's playlist")
            .at("/api/media/playlists/9/items?media_kind=movie&media_id=1"),
        // Household collections and podcasts: everyone reads; the maker or an
        // admin changes one. The fixture's collection and podcast 1 belong to
        // someone else, so here only the admin may.
        m("GET", "/api/media/collections", Member, "the household's collections"),
        m("POST", "/api/media/collections", Member, "makes a collection").body(json!({"name": "c"})),
        m("GET", "/api/media/collections/{id}", Member, "one collection").at("/api/media/collections/1"),
        m("PUT", "/api/media/collections/{id}", Admin, "renames someone else's collection")
            .at("/api/media/collections/1").body(json!({"name": "d"})),
        m("DELETE", "/api/media/collections/{id}", Admin, "deletes someone else's collection")
            .at("/api/media/collections/1"),
        m("POST", "/api/media/collections/{id}/items", Admin, "adds to someone else's collection")
            .at("/api/media/collections/1/items").body(json!({"media_kind": "movie", "media_id": 1})),
        m("DELETE", "/api/media/collections/{id}/items", Admin, "removes from someone else's collection")
            .at("/api/media/collections/1/items?media_kind=movie&media_id=1"),
        m("GET", "/api/media/podcasts", Member, "the household's podcasts"),
        m("POST", "/api/media/podcasts", Member, "subscribes to a podcast")
            .body(json!({"feed_url": "http://127.0.0.1:9/feed"})),
        m("DELETE", "/api/media/podcasts/{id}", Admin, "drops someone else's subscription").at("/api/media/podcasts/1"),
        m("POST", "/api/media/podcasts/{id}/refresh", Admin, "refetches someone else's subscription")
            .at("/api/media/podcasts/1/refresh"),
        m("GET", "/api/media/podcasts/{id}/episodes", Member, "a podcast's episodes")
            .at("/api/media/podcasts/1/episodes"),
        m("GET", "/api/media/subtitles/status", Member, "whether a subtitle job is running"),
        m("GET", "/api/media/markers", Member, "a title's intro and credits marks")
            .at("/api/media/markers?media_kind=movie&media_id=1"),
        // Room correction, behind ROOM_CORRECTION_ENABLED: everyone reads; the
        // maker or an admin changes one. Session and profile 1 are someone
        // else's here.
        m("GET", "/api/media/room/sessions", Member, "the household's room measurements"),
        m("POST", "/api/media/room/sessions", Member, "starts measuring a room")
            .body(json!({"name": "r", "layout": "2.0"})),
        m("DELETE", "/api/media/room/sessions/{id}", Admin, "ends someone else's measurement")
            .at("/api/media/room/sessions/1"),
        m("GET", "/api/media/room/sessions/{id}/signal.m4a", Member, "the test sound")
            .at("/api/media/room/sessions/1/signal.m4a"),
        m("POST", "/api/media/room/sessions/{id}/captures", Admin, "adds a recording to someone else's measurement")
            .at("/api/media/room/sessions/1/captures?seat=1&spot=1"),
        m("POST", "/api/media/room/sessions/{id}/solve", Admin, "computes someone else's correction, minutes of CPU")
            .at("/api/media/room/sessions/1/solve"),
        m("GET", "/api/media/room/profiles", Member, "the household's room corrections"),
        m("DELETE", "/api/media/room/profiles/{id}", Admin, "deletes someone else's correction")
            .at("/api/media/room/profiles/1"),
        // Library operations: owner-only.
        m("GET", "/api/media/scan/status", Admin, "the last scan report, which names files on the server"),
        m("PUT", "/api/media/markers", Admin, "edits a title's marks").body(
            json!({"media_kind": "movie", "media_id": 1, "marker_type": "intro", "start_secs": 1, "end_secs": 9})),
        m("DELETE", "/api/media/markers", Admin, "deletes a title's marks")
            .at("/api/media/markers?media_kind=movie&media_id=1&marker_type=intro"),
        m("GET", "/api/media/markers/coverage", Admin, "how far marker detection has got"),
        m("GET", "/api/media/content-marks/{kind}/{id}", Rated, "where a title's filtered scenes are")
            .at("/api/media/content-marks/{title}").kinds(&["movie", "episode"]),
        m("POST", "/api/media/content-reports", Member, "reports a wrong or missed cut")
            .body(json!({"media_kind":"movie","media_id":1,"kind":"missed","position_ms":5})),
        m("PUT", "/api/media/content-marks", Admin, "stores what the analyzer found in a title")
            .body(json!({"media_kind":"movie","media_id":1,"analyzer_version":"x","duration_ms":1000,"checked":[],"marks":[]})),
        m("POST", "/api/media/content-marks/manual", Admin, "adds a filter mark for everyone")
            .body(json!({"media_kind":"movie","media_id":1,"category":"sex","level":1,"start_ms":1,"end_ms":9,"action":"skip"})),
        m("GET", "/api/media/content-marks/review", Admin, "the titles waiting for a filter review"),
        m("GET", "/api/media/content-marks/review/{kind}/{id}", Admin, "every filter mark of a title")
            .at("/api/media/content-marks/review/movie/1"),
        m("PUT", "/api/media/content-marks/{id}", Admin, "decides on a filter mark")
            .at("/api/media/content-marks/1")
            .body(json!({"status":"approved"})),
        m("POST", "/api/media/content-marks/reviewed", Admin, "signs a title's filter review off")
            .body(json!({"media_kind":"movie","media_id":1,"categories":["sex"]})),
        m("DELETE", "/api/media/content-marks/{id}", Admin, "deletes a filter mark")
            .at("/api/media/content-marks/1"),
        m("GET", "/api/media/content-reports", Admin, "who reported which cut"),
        m("POST", "/api/media/subtitles/{kind}/{id}/download", Admin, "spends the subtitle provider's quota")
            .at("/api/media/subtitles/movie/1/download").body(json!({"language": "en"})),
        m("POST", "/api/media/subtitles/{kind}/{id}/transcribe", Admin, "runs a long transcription job")
            .at("/api/media/subtitles/movie/1/transcribe").body(json!({"language": "en"})),
        m("POST", "/api/media/scan", Admin, "starts a full library scan"),
        m("POST", "/api/media/refresh/{kind}/{id}", Admin, "refetches a title's metadata")
            .at("/api/media/refresh/movie/1"),
        m("GET", "/api/media/match/{kind}/{id}/candidates", Admin, "candidates for fixing a match")
            .at("/api/media/match/movie/1/candidates?q=x"),
        m("POST", "/api/media/match/{kind}/{id}", Admin, "rewrites a title's match")
            .at("/api/media/match/movie/1").body(json!({"tmdb_id": 1})),
        m("GET", "/api/media/duplicates", Admin, "duplicate files, for cleanup"),
        m("GET", "/api/media/language-checks", Admin, "files the language gate flagged"),
        m("GET", "/api/media/second-reading", Admin, "matches the scanner would change, with library paths"),
        m("GET", "/api/media/moments", Admin, "how far the subtitle index has got"),
        m("POST", "/api/media/moments/search", Internal, "lines of any title, for the gateway to put under the cap")
            .body(json!({"query": "never tell me the odds"})),
        m("POST", "/api/media/import/backup", Internal, "copies media.db before the gateway's import"),
        m("POST", "/api/media/import/watch", Internal, "writes any member's history, for the gateway's import")
            .body(json!({"sub": "local:x", "old_positions": false, "plays": []})),
        m("GET", "/api/media/subtitles/coverage", Admin, "how much of the library has subtitles"),
        m("GET", "/api/media/subtitles/schedule", Admin, "when background subtitle preparation may run"),
        m("PUT", "/api/media/subtitles/schedule", Admin, "sets when background subtitle preparation may run")
            .body(json!({"mode": "off"})),
    ]);

    // ---- transcoder ----------------------------------------------------------------------
    let t = |method, path, access, purpose| row(Transcoder, method, path, access, purpose);
    let hls = (K::Remux, "media:session:s1");
    v.extend([
        t(
            "GET",
            "/health",
            Internal,
            "the transcoder's own container probe",
        ),
        t(
            "GET",
            "/version",
            Internal,
            "the transcoder's own build info",
        ),
        t(
            "POST",
            "/api/transcode/grant",
            Internal,
            "media-core starts a session on a file path",
        )
        .body(json!({})),
        t(
            "POST",
            "/api/transcode/warm",
            Internal,
            "media-core prewarms a file path",
        )
        .body(json!({"path": "/x"})),
        t(
            "POST",
            "/api/transcode/langid",
            Internal,
            "media-core's language gate runs speech recognition on a file path",
        )
        .body(json!({"path": "/x", "windows": []})),
        t(
            "POST",
            "/api/transcode/subtext",
            Internal,
            "media-core's subtitle index copies text tracks out of a file path",
        )
        .body(json!({"path": "/x", "streams": [2]})),
        t(
            "POST",
            "/api/transcode/subtitles/prepare",
            Internal,
            "media-core's nightly pass prepares a file path's subtitles",
        )
        .body(json!({"path": "/x"})),
        t(
            "POST",
            "/api/transcode/subtitles/tracks",
            Internal,
            "media-core lists a file path's prepared subtitles",
        )
        .body(json!({"path": "/x"})),
        t(
            "POST",
            "/api/transcode/subtitles/track",
            Internal,
            "media-core reads a file path's dialogue, whatever the rating",
        )
        .body(json!({"path": "/x", "key": "emb-2"})),
        t(
            "GET",
            "/api/transcode/sessions",
            Member,
            "the caller's own sessions; an admin sees all",
        ),
        t(
            "GET",
            "/api/transcode/session/{id}/index.m3u8",
            Member,
            "a session's manifest, by its grant or its owner",
        )
        .at("/api/transcode/session/s1/index.m3u8")
        .or_token(hls.0, hls.1),
        t(
            "GET",
            "/api/transcode/session/{id}/subtitles",
            Member,
            "a session's subtitle tracks, by its grant or its owner",
        )
        .at("/api/transcode/session/s1/subtitles")
        .or_token(hls.0, hls.1),
        t(
            "GET",
            "/api/transcode/session/{id}/subs/{file}",
            Member,
            "a session's dialogue, by its grant or its owner",
        )
        .at("/api/transcode/session/s1/subs/emb-2.vtt")
        .or_token(hls.0, hls.1),
        t(
            "GET",
            "/api/transcode/session/{id}/{segment}",
            Member,
            "a session's segments, by its grant or its owner",
        )
        .at("/api/transcode/session/s1/seg0.ts")
        .or_token(hls.0, hls.1),
        t(
            "POST",
            "/api/transcode/session/{id}/heartbeat",
            Member,
            "keeps a session alive",
        )
        .at("/api/transcode/session/s1/heartbeat")
        .or_token(hls.0, hls.1),
        t(
            "POST",
            "/api/transcode/session/{id}/seek",
            Member,
            "moves a session's playhead",
        )
        .at("/api/transcode/session/s1/seek")
        .body(json!({"position_secs": 5, "start_secs": 5}))
        .or_token(hls.0, hls.1),
        t(
            "POST",
            "/api/transcode/session/{id}/stop",
            Member,
            "ends a session",
        )
        .at("/api/transcode/session/s1/stop")
        .or_token(hls.0, hls.1),
    ]);

    // ---- iptv -----------------------------------------------------------------------------
    let i = |method, path, access, purpose| row(Iptv, method, path, access, purpose);
    let by = |k, rid| Token(k, Some(rid), Capped::GrantDecided);
    v.extend([
        i(
            "GET",
            "/healthz",
            Internal,
            "the iptv service's own container probe",
        ),
        i(
            "POST",
            "/internal/members/{sub}/revoke-playlist-tokens",
            Internal,
            "the gateway revokes a member's tokens",
        )
        .at("/internal/members/{other_sub}/revoke-playlist-tokens"),
        i(
            "DELETE",
            "/internal/members/{sub}",
            Internal,
            "the gateway erases a member's iptv data",
        )
        .at("/internal/members/{other_sub}"),
        i(
            "POST",
            "/internal/availability",
            Internal,
            "the gateway tags suggestions",
        )
        .body(json!({"tmdb_ids": [1]})),
        i(
            "GET",
            "/internal/activity",
            Internal,
            "media-core asks whether anything is streaming or recording",
        ),
        i(
            "GET",
            "/api/iptv/categories",
            Member,
            "channel and catalog categories",
        )
        .at("/api/iptv/categories?kind=live"),
        i("GET", "/api/iptv/live", Member, "the channel list"),
        i(
            "GET",
            "/api/iptv/tuners",
            Admin,
            "the household's tuners and their addresses",
        ),
        i("POST", "/api/iptv/tuners", Admin, "adds a tuner by address").body(json!({})),
        i(
            "POST",
            "/api/iptv/tuners/discover",
            Admin,
            "looks for tuners on the network",
        ),
        i(
            "GET",
            "/api/iptv/tuners/{device}/scan",
            Admin,
            "a channel scan's progress",
        )
        .at("/api/iptv/tuners/none/scan"),
        i(
            "POST",
            "/api/iptv/tuners/{device}/scan",
            Admin,
            "starts a channel scan",
        )
        .at("/api/iptv/tuners/none/scan"),
        i(
            "GET",
            "/api/iptv/tuners/{device}/lineup",
            Admin,
            "a tuner's channels",
        )
        .at("/api/iptv/tuners/none/lineup"),
        i(
            "POST",
            "/api/iptv/tuners/{device}/lineup",
            Admin,
            "reads a tuner's channels again",
        )
        .at("/api/iptv/tuners/none/lineup"),
        i(
            "PUT",
            "/api/iptv/tuners/{device}/channels/{stream_id}",
            Admin,
            "lists a channel in the guide or takes it out",
        )
        .at("/api/iptv/tuners/none/channels/9000100005001")
        .body(json!({})),
        i(
            "DELETE",
            "/api/iptv/tuners/{device}",
            Admin,
            "forgets a tuner",
        )
        .at("/api/iptv/tuners/none"),
        i("GET", "/api/iptv/vod", Member, "the on-demand list"),
        i("GET", "/api/iptv/vod/{id}", Member, "one on-demand title").at("/api/iptv/vod/7"),
        i("GET", "/api/iptv/series", Member, "the series list"),
        i("GET", "/api/iptv/series/{id}", Member, "one series").at("/api/iptv/series/7"),
        i("GET", "/api/iptv/epg/now", Member, "what is on now")
            .at("/api/iptv/epg/now?channelIds=7"),
        i(
            "GET",
            "/api/iptv/epg/channel/{id}",
            Member,
            "one channel's guide",
        )
        .at("/api/iptv/epg/channel/7"),
        i("GET", "/api/iptv/epg/grid", Member, "the guide grid"),
        i("GET", "/api/iptv/epg/search", Member, "guide search").at("/api/iptv/epg/search?q=seven"),
        i(
            "GET",
            "/api/iptv/favorites",
            Member,
            "the caller's favorites",
        ),
        i(
            "POST",
            "/api/iptv/favorites",
            Member,
            "adds the caller's favorite",
        )
        .body(json!({"kind": "live", "itemId": "7"})),
        i(
            "DELETE",
            "/api/iptv/favorites/{kind}/{item_id}",
            Member,
            "removes the caller's favorite",
        )
        .at("/api/iptv/favorites/live/7"),
        i(
            "GET",
            "/api/iptv/history",
            Member,
            "the caller's watch history",
        ),
        i("POST", "/api/iptv/history", Member, "the caller's playhead")
            .body(json!({"kind": "live", "itemId": "7", "positionSecs": 1})),
        i(
            "GET",
            "/api/iptv/sessions",
            Member,
            "active streams; other members' are redacted",
        ),
        i(
            "DELETE",
            "/api/iptv/sessions/{id}",
            Member,
            "ends the caller's own stream",
        )
        .at("/api/iptv/sessions/none"),
        // Every way to start live or on-demand playback closes under a cap.
        i(
            "POST",
            "/api/iptv/playlist/token",
            Uncapped,
            "mints a 90-day export of the whole channel list",
        )
        .body(json!({})),
        i(
            "GET",
            "/api/iptv/playlist/tokens",
            Member,
            "the caller's own export tokens",
        ),
        i(
            "DELETE",
            "/api/iptv/playlist/tokens/{jti}",
            Member,
            "revokes the caller's own export token",
        )
        .at("/api/iptv/playlist/tokens/none"),
        i(
            "GET",
            "/api/iptv/playlist.m3u",
            Token(K::Playlist, None, Capped::Rechecked),
            "the export itself, for an external player with no cookie",
        ),
        i(
            "POST",
            "/api/iptv/stream/live/{id}/grant",
            Uncapped,
            "starts a live channel",
        )
        .at("/api/iptv/stream/live/7/grant"),
        i(
            "POST",
            "/api/iptv/stream/catchup/{id}/grant",
            Uncapped,
            "starts a past programme",
        )
        .at("/api/iptv/stream/catchup/7/grant?start=2026-01-01T00:00:00Z&duration=30"),
        i(
            "POST",
            "/api/iptv/stream/vod/{id}/grant",
            Uncapped,
            "starts an on-demand title",
        )
        .at("/api/iptv/stream/vod/7/grant"),
        i(
            "POST",
            "/api/iptv/stream/series/{id}/grant",
            Uncapped,
            "starts a series episode",
        )
        .at("/api/iptv/stream/series/7/grant"),
        i(
            "GET",
            "/api/iptv/stream/live/{file}",
            by(K::Live, "7"),
            "a live channel's bytes",
        )
        .at("/api/iptv/stream/live/7.ts"),
        i(
            "GET",
            "/api/iptv/stream/live/{id}/remux/index.m3u8",
            by(K::Remux, "7"),
            "a live channel's manifest",
        )
        .at("/api/iptv/stream/live/7/remux/index.m3u8?v=live%3A7"),
        i(
            "GET",
            "/api/iptv/stream/live/{id}/remux/seg",
            Token(K::Remux, None, Capped::GrantDecided),
            "a live channel's segments, bound to a remux session",
        )
        .at("/api/iptv/stream/live/7/remux/seg?s=seg0.ts"),
        i(
            "GET",
            "/api/iptv/stream/catchup/{id}/{start}/{file}",
            by(K::Catchup, "7|2026-01-01T00:00:00.000Z|30"),
            "a past programme's bytes",
        )
        .at("/api/iptv/stream/catchup/7/2026-01-01T00:00:00.000Z/30.ts"),
        i(
            "GET",
            "/api/iptv/stream/vod/{id}/{ext}",
            by(K::Vod, "7"),
            "an on-demand title's bytes",
        )
        .at("/api/iptv/stream/vod/7/mp4"),
        i(
            "GET",
            "/api/iptv/stream/series/{id}/{ext}",
            by(K::Series, "7"),
            "a series episode's bytes",
        )
        .at("/api/iptv/stream/series/7/mp4"),
        i(
            "GET",
            "/api/iptv/stream/segment",
            Token(K::Segment, None, Capped::GrantDecided),
            "an HLS segment whose upstream URL is inside the token",
        ),
    ]);
    v
}
