//! The transcoder's slice of the API contract
//! (contract/parts/transcoder.json): the walked route table, one operation
//! per route and in-process conformance. Test-only.
//!
//! Clients reach the session routes through the gateway's `/api/transcode/*`
//! proxy with the `?t=` stream token the playback grant put on the URLs;
//! `/grant` and `/warm` are refused there and only media-core calls them.

use api_contract::part::auth::{INTERNAL, INTERNAL_OPEN};
use api_contract::schema::source::DECLARED;
use api_contract::{
    Op, Part, Reg, RouteEntry, any, arr, boolean, constant, int, nullable, obj, ok_true, op,
    string,
};
use serde_json::{Value, json};

use super::*;
use crate::args::HwEncoder;
use crate::concurrency::{Caps, Limiter};

pub(super) fn state(tmp: &tempfile::TempDir) -> AppState {
    AppState {
        sessions: SessionManager::new(
            Limiter::new(Caps::default()),
            "/nonexistent/eex-test/ffmpeg".into(),
            tmp.path().join("sessions"),
            HwEncoder::VideoToolbox,
        ),
        principal_mode: PrincipalMode::Off,
        internal_principal_secret: None,
        langid: LangId::default(),
    }
}

pub(crate) fn routes() -> Vec<RouteEntry> {
    let tmp = tempfile::tempdir().unwrap();
    api_contract::walk(&router(state(&tmp)))
}

fn err() -> Value {
    api_contract::part::generic_error()
}

fn tc(method: &str, path: &str) -> Op {
    op(method, &format!("/api/transcode{path}"))
        .auth(INTERNAL)
        .json(401, err(), DECLARED)
}

/// A per-session route: owner-or-admin, 404 once the session is reaped.
fn session(method: &str, path: &str) -> Op {
    tc(method, path)
        .tag("transcode-session")
        .gate("session-owner-or-admin")
        .client("playback")
        .json(403, err(), DECLARED)
        .json(404, err(), DECLARED)
}

fn operations(reg: &mut Reg) -> Vec<Op> {
    let grant = reg.def(
        "TranscoderGrant",
        api_contract::one_of(vec![
            obj(&[
                ("directPlay", constant(json!(true))),
                ("transcode", constant(json!(false))),
                ("reason", string()),
            ]),
            obj(&[
                ("directPlay", constant(json!(false))),
                ("transcode", constant(json!(true))),
                ("sessionId", string()),
                ("plan", any()),
                ("manifestUrl", string()),
                ("masterUrl", nullable(string())),
                ("heartbeatUrl", string()),
                (
                    "subtitle",
                    nullable(obj(&[
                        ("url", string()),
                        ("language", nullable(string())),
                        ("forced", boolean()),
                    ])),
                ),
            ]),
        ]),
    );
    vec![
        tc("POST", "/grant")
            .tag("internal")
            .sum("Plan and start a transcode session for a file (media-core only; the gateway refuses this path)")
            .body_untyped("application/json", "GrantRequest: media-core's file row, the client caps, media kind/id, start_secs")
            .json(200, grant, DECLARED)
            .json(403, err(), DECLARED)
            .json(415, err(), DECLARED)
            .binary(422, "text/plain", "axum Json rejection")
            .json(500, err(), DECLARED)
            .json(503, obj(&[("error", string()), ("cpuCap?", any())]), DECLARED),
        tc("POST", "/warm")
            .tag("internal")
            .sum("Pre-compute a file's keyframe index (media-core only; the gateway refuses this path)")
            .body(obj(&[("path", string())]), DECLARED)
            .empty(202, "Warm started")
            
            .json(403, err(), DECLARED)
            .json(422, err(), DECLARED),
        tc("POST", "/langid")
            .tag("internal")
            .sum("Identify the spoken language of a file's audio (media-core's language gate)")
            .body(obj(&[("path", string())]), DECLARED)
            .unspecified(200, "the language-id result")
            
            .json(403, err(), DECLARED)
            .json(422, err(), DECLARED)
            .json(503, err(), DECLARED),
        session("GET", "/session/{id}/index.m3u8")
            .sum("The session's HLS playlist (a finite VOD playlist for native Apple players)")
            .binary(200, "application/vnd.apple.mpegurl", "The playlist")
            .json(503, err(), DECLARED),
        session("GET", "/session/{id}/{segment}")
            .sum("One HLS asset of the session: a media segment, init segment, audio rendition playlist or the sidecar subtitles.vtt")
            .binary(200, "*/*", "The asset")
            .binary(206, "*/*", "A byte range")
            .json(400, err(), DECLARED),
        session("POST", "/session/{id}/heartbeat")
            .sum("Keep the session alive while playing; 404 means it was reaped and playback must be re-granted")
            .ok(ok_true()),
        session("POST", "/session/{id}/seek")
            .sum("Restart the encoder at a new position")
            .q("to", int())
            .ok(obj(&[("ok", constant(json!(true))), ("to", int())]))
            .binary(400, "text/plain", "axum Query rejection: `to` missing or not an integer")
            .json(503, err(), DECLARED),
        session("POST", "/session/{id}/stop")
            .sum("End the session and free its encoder slot")
            .ok(ok_true()),
        tc("GET", "/sessions")
            .tag("transcode-session")
            .sum("Active transcode sessions: the caller's own (admin: all)")
            .ok(obj(&[
                ("sessions", arr(any())),
                ("active", int()),
                ("active_cpu", int()),
            ])),
        op("GET", "/health")
            .tag("internal")
            .sum("Liveness and encoder slot usage (private listener)")
            .auth(INTERNAL_OPEN)
            .ok(obj(&[
                ("ok", constant(json!(true))),
                ("service", constant(json!("transcoder"))),
                ("active", int()),
                ("active_cpu", int()),
                ("max_total", int()),
                ("max_cpu", int()),
            ])),
        op("GET", "/version")
            .tag("internal")
            .sum("Build version (private listener)")
            .auth(INTERNAL_OPEN)
            .ok(obj(&[("service", constant(json!("transcoder"))), ("version", string())])),
    ]
}

pub(crate) fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("transcoder", routes(), ops, reg.finish())
}

#[test]
fn contract_part_is_current() {
    api_contract::check_part(&part(), &Default::default());
}

/// Replay tests/vectors/api-transcoder.json against the real router (no
/// session running: the control routes and their not-found answers).
#[tokio::test]
async fn real_responses_conform_to_the_contract() {
    let part = part();
    let tmp = tempfile::tempdir().unwrap();
    let app = router(state(&tmp));
    let file = api_contract::flows::load("tests/vectors/api-transcoder.json");
    let mut rec = api_contract::part::Recorder::new(&part);
    let failures = api_contract::flows::replay(&app, &file, &mut rec, |_| vec![]).await;
    api_contract::check_conformance(&rec.finish(), &failures);
}
