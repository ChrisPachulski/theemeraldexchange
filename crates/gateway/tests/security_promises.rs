//! The gateway's real router on a loopback port, for
//! `scripts/security/suite/promises.mjs`, which plays the third parties and
//! checks what the household was promised: who may join, what revoking ends,
//! what a member may never switch off. On its own, `cargo test` has nothing
//! to ask here and this returns at once.
//!
//! It is laid over older commits too. Each `seam` line stands alone, so one
//! that names what a commit does not have yet can be cut out.

use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serve() {
    let Ok(port) = std::env::var("SECURITY_PROMISES_PORT") else {
        return;
    };
    let fake = std::env::var("SECURITY_PROMISES_FAKE").expect("where the fakes listen");
    let at = |host: &str| format!("{fake}/@{host}");
    let mut config =
        gateway::config::Config::from_lookup(|k| std::env::var(k).ok()).expect("gateway config");
    seams(&mut config, &at);
    let pool = auth::db::open(&config.auth.server_db_path)
        .await
        .expect("server.db");
    let mut state = gateway::AppState::new(pool, config);
    providers(&mut state, &at);
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}"))
        .await
        .expect("bind");
    axum::serve(listener, gateway::router(state))
        .await
        .expect("serve");
}

#[rustfmt::skip]
fn seams(c: &mut gateway::config::Config, at: &dyn Fn(&str) -> String) {
    c.ext.tmdb_base = at("api.themoviedb.org/3");
    c.ext.omdb_base = at("www.omdbapi.com/");
    c.ext.wikidata_sparql = at("query.wikidata.org/sparql");
    c.ext.rt_base = at("www.rottentomatoes.com/");
    c.ext.anthropic_base = at("api.anthropic.com");
    c.ext.ytresolve_bin = "/nonexistent/ytresolve".into();
    c.ext.ytdlp_bin = "/nonexistent/ytdlp".into();
}

#[rustfmt::skip]
fn providers(s: &mut gateway::AppState, at: &dyn Fn(&str) -> String) {
    s.auth.plex = Arc::new(auth::plex::Plex::at(&at("plex.tv")));
    s.auth.workos = Arc::new(auth::workos::Workos::at(&at("api.workos.com")));
    s.auth.apple_jwks = Arc::new(auth::jwks::Jwks::apple_at(&at("appleid.apple.com/auth/keys")));
    s.auth.google_jwks = Arc::new(auth::jwks::Jwks::google_at(&at("www.googleapis.com/oauth2/v3/certs")));
}
