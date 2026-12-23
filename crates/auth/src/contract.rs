//! The auth router's slice of the API contract (contract/parts/auth.json):
//! the walked route table, one operation per route and in-process
//! conformance against tests/vectors/api-auth.json. Test-only.
//!
//! Response schemas are schemars-derived from the structs the handlers
//! serialize where one exists (`#[cfg_attr(test, derive(JsonSchema))]` beside
//! `Serialize`); bodies a handler builds with `json!` are declared here and
//! held to the real responses by the conformance test.

use api_contract::part::auth::{ADMIN, PUBLIC, SESSION};
use api_contract::schema::source::{DECLARED, DERIVED};
use api_contract::{
    Op, Part, Reg, RouteEntry, any, boolean, constant, enum_str, int, nullable, num, obj, ok_true,
    op, string,
};
use serde_json::{Value, json};

use crate::testutil;

pub(crate) async fn routes() -> Vec<RouteEntry> {
    let (_db, state) = testutil::state().await;
    api_contract::walk(&crate::router(state))
}

/// 401 from the reconcile gate, 403 for a non-admin on an admin route.
fn session(o: Op) -> Op {
    o.auth(SESSION).json(
        401,
        obj(&[
            ("error", constant(json!("unauthenticated"))),
            ("reason?", string()),
        ]),
        DECLARED,
    )
}

fn admin(o: Op) -> Op {
    session(o).auth(ADMIN).json(
        403,
        obj(&[
            ("error", constant(json!("forbidden"))),
            ("reason", constant(json!("admin_only"))),
        ]),
        DECLARED,
    )
}

/// The sign-in routes share the limiter's 429 and the body-size 413.
fn signin(o: Op) -> Op {
    o.auth(PUBLIC)
        .gate("rate-limited")
        .err(413, &["body_too_large"])
        .err(429, &["rate_limited", "plex_rate_limited"])
        .err(500, &["internal"])
}

fn operations(reg: &mut Reg) -> Vec<Op> {
    let role = reg.r::<crate::Role>();
    let session_user = reg.r::<crate::session::Session>();
    // What every device pairing answers once authorized: the Bearer and who
    // it is for. device_link serializes this struct; the Apple/Google/WorkOS
    // native paths build the same object with json!.
    let device_authorized = reg.r::<crate::device_link::Authorized>();
    let denied = reg.def(
        "SignInDenied",
        obj(&[
            ("status", constant(json!("denied"))),
            (
                "reason",
                enum_str(&[
                    "no_invite",
                    "invite_invalid",
                    "invite_expired",
                    "invite_used",
                    "invite_revoked",
                    "access_revoked",
                    "plex_sign_in_closed",
                ]),
            ),
        ]),
    );
    let pending = reg.def(
        "PairingPending",
        obj(&[("status", constant(json!("pending")))]),
    );
    let cookie_user = reg.def(
        "CookieSignInAuthorized",
        obj(&[
            ("status", constant(json!("authorized"))),
            (
                "user",
                obj(&[
                    ("sub", string()),
                    ("username", string()),
                    ("role", role.clone()),
                    ("email?", string()),
                ]),
            ),
        ]),
    );
    let identity_body = reg.def(
        "IdentityTokenSignIn",
        obj(&[
            ("identity_token", string()),
            ("nonce?", string()),
            ("invite_code?", string()),
            ("name?", any()),
            ("device_id?", string()),
            ("device_name?", string()),
            ("device_platform?", string()),
        ]),
    );
    let device_fields = |extra: &[(&str, Value)]| {
        let mut fields = vec![
            ("device_id", string()),
            ("device_name", string()),
            ("device_platform", string()),
        ];
        fields.extend(extra.iter().cloned());
        obj(&fields)
    };
    let rename_body = obj(&[("device_name", string())]);
    let invalid_body = obj(&[
        ("error", constant(json!("invalid_body"))),
        ("message", string()),
    ]);

    let identity_signin = |path: &str, provider: &str| {
        signin(op("POST", path))
            .tag("auth")
            .sum(&format!(
                "Verify a {provider} identity token; mint a device Bearer (device fields present) or set the session cookie"
            ))
            .gate("native-bootstrap-csrf-exemption")
            .client("auth")
            .body(identity_body.clone(), DECLARED)
            .json(
                200,
                api_contract::one_of(vec![device_authorized.clone(), cookie_user.clone()]),
                DECLARED,
            )
            .err(
                400,
                &[
                    "missing identity_token",
                    "invalid_nonce",
                    "incomplete_device_fields",
                    "invalid_body",
                ],
            )
            .json(
                401,
                obj(&[("error", constant(json!("invalid_identity_token"))), ("reason", string())]),
                DECLARED,
            )
            .json(403, denied.clone(), DECLARED)
            .err(503, &[&format!("{}_not_configured", provider.to_lowercase())])
    };

    vec![
        op("GET", "/api/me")
            .tag("auth")
            .sum("The reconciled caller (sub, username, role, auth_mode)")
            .auth(SESSION)
            .client("auth")
            .json(200, obj(&[("user", session_user)]), DERIVED)
            .json(
                401,
                obj(&[
                    ("error", constant(json!("unauthenticated"))),
                    ("reason?", string()),
                ]),
                DECLARED,
            ),
        op("POST", "/api/auth/logout")
            .tag("auth")
            .sum("Clear the session cookie (best-effort Plex sign-out first)")
            .auth(PUBLIC)
            .client("auth")
            .ok(ok_true()),
        op("GET", "/api/auth/methods")
            .tag("auth")
            .sum("Which sign-in providers this install has configured")
            .auth(PUBLIC)
            .client("auth")
            .ok(obj(&[
                ("plex", boolean()),
                ("apple", boolean()),
                ("google", boolean()),
                ("workos", boolean()),
            ])),
        signin(op("GET", "/api/auth/apple/nonce"))
            .tag("auth")
            .sum("Issue a single-use nonce for the native Sign in with Apple device pairing")
            .client("auth")
            .ok(obj(&[("nonce", string()), ("expires_in", int())]))
            .err(503, &["apple_not_configured"]),
        identity_signin("/api/auth/apple", "Apple"),
        identity_signin("/api/auth/google", "Google"),
        op("GET", "/api/auth/plex/config")
            .tag("auth")
            .sum("The non-secret Plex client identifier and product label")
            .auth(PUBLIC)
            .ok(obj(&[("clientId", string()), ("product", string())]))
            .err(503, &["plex_not_configured"]),
        signin(op("POST", "/api/auth/plex/check"))
            .tag("auth")
            .sum("Poll a Plex PIN; on success set the session cookie")
            .body(
                obj(&[
                    ("pinId", api_contract::one_of(vec![int(), string()])),
                    ("invite_code?", string()),
                ]),
                DECLARED,
            )
            .json(
                200,
                api_contract::one_of(vec![
                    pending.clone(),
                    reg.r::<crate::plex::signin::Authorized>(),
                ]),
                DECLARED,
            )
            .json(400, api_contract::part::generic_error(), DECLARED)
            .json(403, denied.clone(), DECLARED)
            .err(502, &["plex_unavailable"])
            .err(503, &["plex_not_configured"]),
        signin(op("POST", "/api/auth/device/poll"))
            .tag("auth")
            .sum("Device pairing over a Plex PIN: poll, then mint a device Bearer")
            .gate("native-bootstrap-csrf-exemption")
            .client("auth")
            .body(
                device_fields(&[
                    ("pinId", api_contract::one_of(vec![int(), string()])),
                    ("invite_code?", string()),
                ]),
                DECLARED,
            )
            .json(
                200,
                api_contract::one_of(vec![
                    pending.clone(),
                    reg.r::<crate::plex::device::Authorized>(),
                ]),
                DECLARED,
            )
            .json(400, api_contract::part::generic_error(), DECLARED)
            .json(403, denied.clone(), DECLARED)
            .err(502, &["plex_unavailable"])
            .err(503, &["plex_not_configured", "device_pairing_unavailable"]),
        op("GET", "/api/auth/workos/start")
            .tag("auth")
            .sum("Redirect to the WorkOS AuthKit hosted login")
            .auth(PUBLIC)
            .q("invite?", string())
            .binary(302, "", "Redirect to WorkOS with the state cookie set")
            .err(503, &["workos_not_configured"]),
        op("GET", "/api/auth/workos/callback")
            .tag("auth")
            .sum("Exchange the WorkOS code, set the session cookie, redirect to the SPA")
            .auth(PUBLIC)
            .q("code?", string())
            .q("state?", string())
            .binary(
                302,
                "",
                "Redirect to the SPA (with ?auth_error= on refusal)",
            )
            .err(503, &["workos_not_configured"]),
        signin(op("POST", "/api/auth/workos/email/start"))
            .tag("auth")
            .sum("Request an email sign-in code")
            .body(obj(&[("email", string())]), DECLARED)
            .ok(ok_true())
            .err(400, &["invalid_email", "invalid_body"])
            .err(503, &["workos_not_configured", "workos_unavailable"]),
        signin(op("POST", "/api/auth/workos/email/verify"))
            .tag("auth")
            .sum("Verify the email code and set the session cookie")
            .body(
                obj(&[
                    ("email", string()),
                    ("code", string()),
                    ("invite_code?", string()),
                ]),
                DECLARED,
            )
            .ok(obj(&[(
                "user",
                obj(&[
                    ("sub", string()),
                    ("username", string()),
                    ("role", role.clone()),
                    ("email", nullable(string())),
                ]),
            )]))
            .err(400, &["invalid_request", "invalid_body"])
            .err(401, &["email_code_invalid"])
            .json(403, denied.clone(), DECLARED)
            .err(503, &["workos_not_configured", "workos_unavailable"]),
        signin(op("POST", "/api/auth/workos/native/start"))
            .tag("auth")
            .sum("Native WorkOS PKCE: mint a state and return the AuthKit URL")
            .gate("native-bootstrap-csrf-exemption")
            .client("auth")
            .body(
                obj(&[("code_challenge", string()), ("redirect_uri?", string())]),
                DECLARED,
            )
            .ok(obj(&[
                ("url", string()),
                ("state", string()),
                ("redirect_uri", string()),
            ]))
            .err(
                400,
                &[
                    "invalid_code_challenge",
                    "invalid_body",
                    "invalid_redirect_uri",
                ],
            )
            .err(503, &["workos_not_configured"]),
        signin(op("POST", "/api/auth/workos/native"))
            .tag("auth")
            .sum("Native WorkOS PKCE: exchange code + verifier, mint a device Bearer")
            .gate("native-bootstrap-csrf-exemption")
            .client("auth")
            .body(
                device_fields(&[
                    ("code", string()),
                    ("code_verifier", string()),
                    ("state", string()),
                    ("invite_code?", string()),
                ]),
                DECLARED,
            )
            .json(200, device_authorized.clone(), DECLARED)
            .err(
                400,
                &["invalid_request", "missing_device_fields", "invalid_body"],
            )
            .json(401, api_contract::part::generic_error(), DECLARED)
            .json(403, denied.clone(), DECLARED)
            .err(503, &["workos_not_configured", "workos_unavailable"]),
        signin(op("POST", "/api/auth/device/link/start"))
            .tag("device-link")
            .sum("A device with no browser asks for a link code to show on screen")
            .client("auth")
            .body(device_fields(&[]), DECLARED)
            .ok_derived(reg.r::<crate::device_link::Started>())
            .err(400, &["missing_device_fields", "invalid_body"]),
        session(op("POST", "/api/auth/device/link/inspect"))
            .tag("device-link")
            .sum("What a link code would sign in, shown before approving; changes nothing")
            .client("auth")
            .body(obj(&[("code", string())]), DECLARED)
            .ok_derived(reg.r::<crate::device_link::Pending>())
            .err(400, &["invalid_code", "invalid_body"])
            .err(404, &["unknown_code"])
            .err(409, &["already_claimed"])
            .err(410, &["expired"])
            .err(413, &["body_too_large"])
            .err(429, &["rate_limited"]),
        session(op("POST", "/api/auth/device/link/claim"))
            .tag("device-link")
            .sum("A signed-in member approves the device showing this code")
            .client("auth")
            .body(
                obj(&[
                    ("code", string()),
                    ("typed?", boolean()),
                    ("allow_admin?", boolean()),
                ]),
                DECLARED,
            )
            .ok_derived(reg.r::<crate::device_link::Claimed>())
            .err(403, &["confirm_required"])
            .err(400, &["invalid_code", "invalid_body"])
            .err(404, &["unknown_code"])
            .err(409, &["already_claimed"])
            .err(410, &["expired"])
            .err(413, &["body_too_large"]),
        signin(op("POST", "/api/auth/device/link/poll"))
            .tag("device-link")
            .sum("The device polls its code; once claimed, receives its device Bearer")
            .client("auth")
            .body(
                obj(&[("code", string()), ("device_id", string())]),
                DECLARED,
            )
            .json(
                200,
                api_contract::one_of(vec![
                    pending,
                    reg.r::<crate::device_link::Denied>(),
                    device_authorized,
                ]),
                DERIVED,
            )
            .err(400, &["invalid_request", "invalid_body"]),
        session(op("GET", "/api/devices/self"))
            .tag("devices")
            .sum("The caller's own paired devices")
            .client("auth")
            .ok_derived(reg.r::<crate::devices::Devices>()),
        session(op("DELETE", "/api/devices/self"))
            .tag("devices")
            .sum("Revoke every device of the caller")
            .ok(obj(&[
                ("ok", constant(json!(true))),
                ("revoked_count", int()),
            ])),
        session(op("DELETE", "/api/devices/self/{jti}"))
            .tag("devices")
            .sum("Revoke one of the caller's devices")
            .gate("owner")
            .client("auth")
            .ok(obj(&[("ok", constant(json!(true))), ("revoked", string())]))
            .err(404, &["not_found"]),
        session(op("PATCH", "/api/devices/self/{jti}/name"))
            .tag("devices")
            .sum("Rename one of the caller's devices")
            .gate("owner")
            .body(rename_body.clone(), DECLARED)
            .ok_derived(reg.r::<crate::devices::Renamed>())
            .json(400, invalid_body.clone(), DECLARED)
            .err(404, &["not_found"])
            .err(413, &["body_too_large"]),
        admin(op("GET", "/api/admin/devices"))
            .tag("admin")
            .sum("Every paired device across all members")
            .ok_derived(reg.r::<crate::devices::Devices>()),
        admin(op("DELETE", "/api/admin/devices/{jti}"))
            .tag("admin")
            .sum("Revoke any device")
            .ok(obj(&[("ok", constant(json!(true))), ("revoked", string())]))
            .err(404, &["not_found"]),
        admin(op("PATCH", "/api/admin/devices/{jti}/name"))
            .tag("admin")
            .sum("Rename any device")
            .body(rename_body, DECLARED)
            .ok_derived(reg.r::<crate::devices::Renamed>())
            .json(400, invalid_body.clone(), DECLARED)
            .err(404, &["not_found"])
            .err(413, &["body_too_large"]),
        admin(op("GET", "/api/admin/invites"))
            .tag("admin")
            .sum("Outstanding invites, never the plaintext code")
            .ok_derived(reg.r::<crate::admin::Invites>()),
        admin(op("POST", "/api/admin/invites"))
            .tag("admin")
            .sum("Issue an invite; the plaintext code is returned once")
            .body(
                obj(&[
                    ("label?", nullable(string())),
                    ("expiresInDays?", nullable(num())),
                    ("maxUses?", int()),
                    ("role?", role),
                ]),
                DECLARED,
            )
            .json(201, reg.r::<crate::invites::Issued>(), DERIVED)
            .json(400, invalid_body, DECLARED)
            .err(413, &["body_too_large"]),
        admin(op("DELETE", "/api/admin/invites/{prefix}"))
            .tag("admin")
            .sum("Revoke an invite by its code-hash prefix")
            .ok(ok_true())
            .err(404, &["not_found"]),
        admin(op("GET", "/api/admin/members"))
            .tag("admin")
            .sum("Members, active and revoked, with synthesized ADMIN_SUBS owners")
            .ok_derived(reg.r::<crate::admin::Members>()),
        admin(op("DELETE", "/api/admin/members/{sub}"))
            .tag("admin")
            .sum("Revoke a member (cascades to device and playlist tokens)")
            .ok(ok_true())
            .err(404, &["not_found"])
            .json(409, api_contract::part::generic_error(), DECLARED),
    ]
}

pub(crate) async fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("auth", routes().await, ops, reg.finish())
}

#[tokio::test]
async fn contract_part_is_current() {
    api_contract::check_part(&part().await, &Default::default());
}

const MEMBER: &str = "local:01JE2E000000000000000MEMBR";
const ADMIN_SUB: &str = "local:01JE2E000000000000000ADMNN";

/// Replay tests/vectors/api-auth.json against the real router and hold every
/// response to the contract.
#[tokio::test]
async fn real_responses_conform_to_the_contract() {
    let part = part().await;
    let (_db, state) = testutil::state().await;
    testutil::add_named_member(
        &state.pool,
        MEMBER,
        Some("Contract Member"),
        "user",
        "local",
    )
    .await;
    testutil::add_named_member(
        &state.pool,
        ADMIN_SUB,
        Some("Contract Admin"),
        "admin",
        "local",
    )
    .await;
    let member = testutil::cookie(&state, MEMBER, "Contract Member", crate::Role::User);
    let admin = testutil::cookie(&state, ADMIN_SUB, "Contract Admin", crate::Role::Admin);
    let app = crate::router(state);

    let file = api_contract::flows::load("tests/vectors/api-auth.json");
    let mut rec = api_contract::part::Recorder::new(&part);
    let failures = api_contract::flows::replay(&app, &file, &mut rec, |actor| match actor {
        "anonymous" => vec![],
        "member" => vec![("cookie".into(), member.clone())],
        "admin" => vec![("cookie".into(), admin.clone())],
        other => match other.strip_prefix("bearer:") {
            Some(token) => vec![("authorization".into(), format!("Bearer {token}"))],
            None => panic!("unknown actor {other}"),
        },
    })
    .await;
    api_contract::check_conformance(&rec.finish(), &failures);
}
