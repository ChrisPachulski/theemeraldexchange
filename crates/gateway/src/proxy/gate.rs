//! The lookups around [`super::policy`]: who is calling, their section and
//! cap, the title's rating. Nothing here allows anything; it gathers what
//! [`super::policy::clear`] decides on, and turns a refusal into a response.

use axum::Json;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::path::{Target, Unroutable, resolve};
use super::policy::{
    Access, Actor, CallerKind, Cap, Cleared, Deny, Guarded, Rating, clear, decide,
};
use super::token_caller;
use crate::AppState;
use crate::arr::shared::query_pairs;
use crate::parental::{Title, rating_blocked};
use crate::principal::Caller;
use crate::routes::{err, js_str_number};
use crate::stores::Section;

/// A caller before their policy is looked up.
pub enum Who {
    /// No usable credential ([`CallerKind::Anonymous`] or
    /// [`CallerKind::Revoked`]), and the 401 that says why.
    Refused(CallerKind, Response),
    /// The holder of a stream token bound to the target.
    Holder(Actor),
    /// A member, signed in or named by a [`Access::MemberByToken`] token.
    Member(Actor),
}

/// A route table whose stream tokens the gateway can check.
pub trait Gated: Guarded {
    /// Who the request's stream token names; None when it carries none.
    /// Asked only on routes whose policy takes a token. An `Err` is a failed
    /// lookup, not a verdict.
    fn token(
        st: &AppState,
        target: &Target<Self>,
        query: &[(String, String)],
    ) -> impl Future<Output = Result<Option<Who>, Response>> + Send {
        let _ = (st, target, query);
        async { Ok(None) }
    }
}

impl Actor {
    /// A token's subject: the token names no one else about them.
    pub fn from_sub(sub: String, role: auth::Role) -> Actor {
        Actor {
            session: auth::session::Session {
                auth_mode: auth::AuthMode::Local,
                username: String::new(),
                role,
                sub,
                plex_auth_token: None,
            },
            device_id: None,
            login_id: None,
        }
    }

    pub fn caller(&self) -> Caller<'_> {
        Caller {
            role: self.session.role.as_str(),
            device_id: self.device_id.as_deref(),
            login_id: self.login_id.as_deref(),
            ..token_caller(&self.session.sub)
        }
    }
}

/// The session cookie or device bearer.
pub async fn session(st: &AppState, headers: &HeaderMap) -> Result<Who, Response> {
    match auth::authenticate(&st.auth, headers).await {
        Ok(p) => Ok(Who::Member(Actor {
            device_id: p.device.map(|d| d.device_id),
            login_id: p.login_id,
            session: p.session,
        })),
        Err(auth::Rejection::Internal) => Err(auth::Rejection::Internal.into_response()),
        Err(r @ auth::Rejection::AccessRevoked) => {
            Ok(Who::Refused(CallerKind::Revoked, r.into_response()))
        }
        Err(r) => Ok(Who::Refused(CallerKind::Anonymous, r.into_response())),
    }
}

/// A verified token's subject, while they are an allowed member (re-checked
/// on every request, so a revocation reaches an already-minted grant).
pub async fn holder(st: &AppState, sub: String) -> Result<Who, Response> {
    match auth::member_status(&st.auth.pool, &st.config.auth.admin_subs, &sub).await {
        Ok(auth::members::MemberStatus::Allowed) => {
            Ok(Who::Holder(Actor::from_sub(sub, auth::Role::User)))
        }
        Ok(_) => Ok(revoked()),
        Err(e) => Err(e.into_response()),
    }
}

pub fn revoked() -> Who {
    Who::Refused(CallerKind::Revoked, deny(Deny::AccessRevoked))
}

pub fn invalid(refusal: Response) -> Who {
    Who::Refused(CallerKind::Anonymous, refusal)
}

/// The credential the route's policy asks for.
pub async fn identify<Id: Gated>(
    st: &AppState,
    parts: &Parts,
    target: &Target<Id>,
) -> Result<Who, Response> {
    let access = target.id().policy().access;
    if matches!(
        access,
        Access::Token | Access::TokenOrMember | Access::MemberByToken
    ) && let Some(who) = Id::token(st, target, &query_pairs(&parts.uri)).await?
    {
        return Ok(who);
    }
    match access {
        Access::Token | Access::MemberByToken => Ok(invalid(deny(Deny::Unauthenticated))),
        _ => session(st, &parts.headers).await,
    }
}

/// Look up what the policy needs to know about `who`, and decide.
pub async fn admit<Id: Gated>(
    st: &AppState,
    target: &Target<Id>,
    who: Who,
) -> Result<Cleared, Response> {
    let policy = target.id().policy();
    let (actor, signed_in) = match who {
        Who::Refused(kind, refusal) => {
            // A credential's own refusal says more than the bare denial.
            return Err(match decide(policy, kind, false, Rating::Unknown) {
                Err(Deny::Unauthenticated | Deny::AccessRevoked) | Ok(()) => refusal,
                Err(other) => deny(other),
            });
        }
        Who::Holder(actor) => (actor, false),
        Who::Member(actor) => (actor, true),
    };
    let session = &actor.session;
    let mut kind = match (signed_in, session.role) {
        (false, _) => CallerKind::TokenHolder,
        (true, auth::Role::Admin) => CallerKind::Admin,
        (true, _) if actor.device_id.is_some() => CallerKind::LinkedDevice,
        (true, _) => CallerKind::Member,
    };
    let (mut live, mut title) = (true, Rating::Unknown);
    let member = matches!(kind, CallerKind::Member | CallerKind::LinkedDevice);
    if member && !matches!(policy.access, Access::ServerOnly | Access::Admin) {
        let policies = &st.stores.policies;
        if policy.live
            && let Err(res) = policies.require_section(session, Section::Live).await
        {
            if res.status() != StatusCode::FORBIDDEN {
                return Err(res);
            }
            live = false;
        }
        if live
            && policy.cap != Cap::Exempt
            && policies
                .cap_blocks_unrated(session)
                .await
                .map_err(IntoResponse::into_response)?
        {
            kind = CallerKind::CappedMember;
            if policy.cap == Cap::Title {
                title = rating(st, session, target.capture("kind"), target.capture("id")).await?;
            }
        }
    }
    clear(target, actor, kind, live, title).map_err(deny)
}

/// The rating of media-core title `kind/id` against a capped session.
async fn rating(
    st: &AppState,
    session: &auth::session::Session,
    kind: &str,
    id: &str,
) -> Result<Rating, Response> {
    // Like music: audio, and nothing certifies it.
    if kind == "audiobook" {
        return Ok(Rating::Within);
    }
    let Some(title) = Title::parse(kind) else {
        return Ok(Rating::Unknown);
    };
    match rating_blocked(st, session, title, js_str_number(id)).await {
        Ok(false) => Ok(Rating::Within),
        Ok(true) => Ok(Rating::Above),
        Err(e) => Err(e.into_response()),
    }
}

/// The route, or the refusal of a path or method outside the table: nothing
/// is authenticated, minted or sent for one.
// The refusal is the cold path; boxing it buys nothing.
#[allow(clippy::result_large_err)]
pub fn route<Id: Guarded>(parts: &Parts) -> Result<Target<Id>, Response> {
    resolve(&parts.method, parts.uri.path()).map_err(|e| match e {
        Unroutable::Malformed => err(StatusCode::BAD_REQUEST, "bad_path"),
        Unroutable::NoRoute => deny(Deny::NotFound),
    })
}

/// [`route`], [`identify`] and [`admit`].
pub async fn gate<Id: Gated>(
    st: &AppState,
    parts: &Parts,
) -> Result<(Target<Id>, Cleared), Response> {
    let target = route::<Id>(parts)?;
    let who = identify(st, parts, &target).await?;
    let cleared = admit(st, &target, who).await?;
    Ok((target, cleared))
}

pub fn deny(d: Deny) -> Response {
    match d {
        Deny::Unauthenticated => auth::Rejection::Unauthenticated.into_response(),
        Deny::AccessRevoked => err(StatusCode::UNAUTHORIZED, "access_revoked"),
        Deny::AdminOnly => auth::Rejection::AdminOnly.into_response(),
        Deny::SectionBlocked => (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "section_blocked" })),
        )
            .into_response(),
        Deny::RatingBlocked => err(StatusCode::FORBIDDEN, "rating_blocked"),
        Deny::NotFound => err(StatusCode::NOT_FOUND, "not_found"),
    }
}
