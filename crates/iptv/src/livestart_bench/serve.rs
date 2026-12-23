//! The bench's engine and origin kept up for a real browser: the engine's own
//! routes on a loopback port with the viewer's identity added to each request
//! (the gateway's part in production), plus three control routes.
//!
//! - `GET /bench/grant?id=ID&phase=MS`: a watch grant, as the app gets it. The
//!   channel's live clock starts now, `phase` into the source loop.
//! - `GET /bench/release?slot=SLOT`: the app's channel exit; answers once the
//!   provider connection is closed.
//! - `GET /bench/quit`: stop.
//!
//! The first line printed is `LIVESTART_SERVE=http://127.0.0.1:PORT`. The
//! driver is `scripts/live-start-web/measure.ts`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Query, Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use tokio::sync::Notify;

use super::origin::{Origin, Pacing, Source};
use super::{Engine, env, env_or};
use crate::api::router;

type Params = Query<HashMap<String, String>>;

async fn as_viewer(mut req: Request, next: Next) -> Response {
    let bearer = HeaderValue::from_str(&Engine::bearer()).unwrap();
    req.headers_mut().insert(header::AUTHORIZATION, bearer);
    let mut res = next.run(req).await;
    res.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    res
}

async fn grant(State(e): State<Arc<Engine>>, Query(q): Params) -> Response {
    let id = q.get("id").cloned().unwrap_or_else(|| "9001".into());
    let phase = q.get("phase").and_then(|v| v.parse().ok()).unwrap_or(4000);
    if let Some(o) = &e.origin {
        o.arm(&id, phase);
    }
    e.prove(&id);
    let rows = e.last_run_id().await;
    let (url, slot, _) = e.grant(&id).await;
    axum::Json(json!({"url": url, "sessionId": slot, "rows": rows,
        "earlyStart": e.state.config.iptv_early_start}))
    .into_response()
}

async fn release(State(e): State<Arc<Engine>>, Query(q): Params) -> Response {
    let rows = q.get("rows").and_then(|v| v.parse().ok()).unwrap_or(0);
    let saved = e
        .release(q.get("slot").map_or("", |s| s.as_str()), rows)
        .await;
    axum::Json(saved).into_response()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "serves the bench engine to a browser; see scripts/live-start-web"]
async fn serve() {
    if env("LIVESTART_BENCH").is_none() {
        eprintln!("livestart serve skipped: set LIVESTART_BENCH=1");
        return;
    }
    let engine = if let Some(external) = env("LIVESTART_ORIGIN") {
        Engine::start(external.trim_end_matches('/'), None).await
    } else {
        let cache = env("LIVESTART_CACHE").map_or_else(
            || std::env::temp_dir().join("livestart-bench-cache"),
            Into::into,
        );
        let source = Source::encode(&env_or("LIVESTART_GOPS", "1".to_string()), &cache).await;
        let profile = env_or("LIVESTART_PROFILES", "realtime".to_string());
        let pacing = Pacing::parse(&profile).expect("profile: realtime or burst<seconds>");
        let o = Origin::start(source, pacing).await;
        Engine::start(&o.base.clone(), Some(o)).await
    };
    let quit = Arc::new(Notify::new());
    let asked = quit.clone();
    let engine = Arc::new(engine);
    let app = Router::new()
        .route("/bench/grant", get(grant))
        .route("/bench/release", get(release))
        .with_state(engine.clone())
        .route(
            "/bench/quit",
            get(move || async move {
                asked.notify_one();
            }),
        )
        .merge(router(engine.state.clone()))
        .layer(from_fn(as_viewer));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("LIVESTART_SERVE=http://{}", l.local_addr().unwrap());
    // A driver that died never asks to quit.
    let limit = Duration::from_secs(env_or("LIVESTART_SERVE_S", 1800));
    tokio::select! {
        r = async { axum::serve(l, app).await } => r.unwrap(),
        () = quit.notified() => {}
        () = tokio::time::sleep(limit) => {}
    }
}
