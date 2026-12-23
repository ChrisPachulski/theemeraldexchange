//! `reset-password [NAME]`: the way back in for an owner (or, by name, a
//! member) who forgot a local password. A command on the server machine, never
//! a route: being able to run it is the proof.

use std::path::Path;

/// Replace the password in `db_path` and return the text to print. The
/// server may be running: the next sign-in reads the new hash.
pub async fn reset_password(db_path: &str, username: Option<&str>) -> Result<String, String> {
    // auth::db::open would create an empty server.db at a mistyped path.
    if !Path::new(db_path).is_file() {
        return Err(format!("no server database at {db_path}"));
    }
    let pool = auth::db::open(db_path).await.map_err(|e| e.to_string())?;
    let done = auth::local::reset_password(&pool, username).await;
    pool.close().await;
    match done.map_err(|e| e.to_string())? {
        Some((name, password)) => Ok(format!(
            "New password for {name}: {password}\nSign in with it now. Browsers already signed in stay signed in.\n"
        )),
        None => Err(match username {
            Some(name) => format!("no account named {name:?} with a password on this server"),
            None => "this server's owner has no local password (unclaimed, or owned through \
                     ADMIN_SUBS); name an account to reset it"
                .into(),
        }),
    }
}

/// `passkey-passwords`: after moving from version 0.9, whose passkeys are gone,
/// a password for every member who signed in with one. Returns the text to
/// print: one line per member, or nothing when nobody needs one.
pub async fn passkey_passwords(db_path: &str) -> Result<String, String> {
    if !Path::new(db_path).is_file() {
        return Err(format!("no server database at {db_path}"));
    }
    let pool = auth::db::open(db_path).await.map_err(|e| e.to_string())?;
    let given = auth::local::passwords_for_passkey_members(&pool).await;
    pool.close().await;
    Ok(given
        .map_err(|e| e.to_string())?
        .iter()
        .map(|(display, name, password)| {
            format!("{display}: sign in as {name} with password {password}\n")
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_wrong_path_is_an_error_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.db");
        let p = path.to_str().unwrap();
        assert!(reset_password(p, None).await.unwrap_err().contains(p));
        assert!(!path.exists());
        // A real but unclaimed server has nobody to reset.
        auth::db::open(p).await.unwrap().close().await;
        assert!(reset_password(p, None).await.is_err());
        assert_eq!(passkey_passwords(p).await.unwrap(), "");
        assert!(reset_password(p, Some("nobody")).await.is_err());
    }
}
