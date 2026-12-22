//! Test helper, never shipped: print a `Cookie:` value for a session of `sub`,
//! signed with an install's own SESSION_SECRET.
//!
//!   cargo run -p emerald --example eex-session-cookie -- <data-dir | secrets.env> <sub>
//!
//! The smoke test and scripts/measure-install.sh use it to call the library
//! API of a server they started themselves (there is no local sign-in to
//! drive). It grants nothing by itself: the server only accepts the session if
//! `sub` is a member, or is listed in the ADMIN_SUBS it was started with; and
//! it needs read access to the secrets file, which already is full control.

use std::path::PathBuf;

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let (Some(source), Some(sub)) = (args.next(), args.next()) else {
        return Err("usage: eex-session-cookie <data-dir | secrets.env> <sub>".into());
    };
    let mut file = PathBuf::from(&source);
    if file.is_dir() {
        file = file.join(emerald_contracts::firstrun::SECRETS_FILE);
    }
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let secret = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("SESSION_SECRET="))
        .ok_or_else(|| format!("{} has no SESSION_SECRET", file.display()))?;
    let namespace = sub.split(':').next().unwrap_or_default();
    let session = auth::session::Session {
        sub: sub.clone(),
        username: "measure".into(),
        role: auth::Role::Admin,
        auth_mode: auth::AuthMode::parse(namespace)
            .ok_or_else(|| format!("{sub:?} is not a namespaced sub (e.g. local:<ulid>)"))?,
        plex_auth_token: None,
    };
    let key = auth::session::SessionKey::from_secret(secret);
    let now = chrono::Utc::now().timestamp();
    println!(
        "{}={}",
        auth::session::COOKIE_NAME,
        auth::session::mint(&key, &session, now)
    );
    Ok(())
}
