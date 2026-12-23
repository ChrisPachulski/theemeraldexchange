//! `emerald --import-plex` / `eex-gateway import-plex`: bring a household's
//! own Plex history and collections into this server. A command on the server
//! machine, like `reset-password`: whoever can read both databases may run it.
//!
//! The matching and the writing are media_core::plex_import; this is the part
//! that knows the members (server.db, opened read-only) and talks to a person.
//! Whose history goes to whom is never guessed: the Plex server's owner is
//! this server's owner, and every other Plex account waits to be assigned.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use media_core::plex_import::{self as import, matching, source};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection, SqliteConnection};

/// Plex's own account for the person who set its server up.
const PLEX_OWNER: i64 = 1;
/// Lines per reason on screen; the report file has every title.
const SHOWN: usize = 10;
const BACKUPS_KEPT: usize = 5;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Options {
    /// The Plex database or a folder that holds it; None looks where Plex
    /// normally keeps it.
    pub path: Option<PathBuf>,
    /// `PLEX NAME=MEMBER`, as typed.
    pub users: Vec<String>,
    pub yes: bool,
    pub dry_run: bool,
    pub old_positions: bool,
}

pub const HELP: &str = "\
    --import-plex [PATH]
                       Bring your Plex watch history and collections here. PATH
                       is the \"Plex Media Server\" folder or its database;
                       without it the usual places are tried. Shows what it
                       would do, then asks. Works while both servers run; Plex's
                       files are only read.
    --plex-user \"PLEX NAME=MEMBER\"
                       Whose history goes to whom (repeatable). The Plex owner
                       goes to this server's owner by itself; anyone else is
                       imported only when named here. MEMBER \"none\" leaves
                       that account out.
    --dry-run          With --import-plex: show the counts and stop.
    --yes              With --import-plex: import without asking.
    --plex-old-positions
                       Also carry titles left half-played over 16 weeks ago.
";

impl Options {
    /// Take one of this command's own flags; false when it is not one.
    pub fn flag(
        &mut self,
        flag: &str,
        value: impl FnOnce() -> Result<String, String>,
    ) -> Result<bool, String> {
        match flag {
            "--plex-user" => self.users.push(value()?),
            "--yes" => self.yes = true,
            "--dry-run" => self.dry_run = true,
            "--plex-old-positions" => self.old_positions = true,
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// `import-plex [PATH] [flags]`.
    pub fn parse(mut argv: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut o = Options::default();
        while let Some(arg) = argv.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
                _ => (arg.clone(), None),
            };
            let value = || {
                inline
                    .or_else(|| argv.next())
                    .ok_or_else(|| format!("{flag} needs a value"))
            };
            if o.flag(&flag, value)? {
                continue;
            }
            if arg.starts_with('-') || o.path.is_some() {
                return Err(format!(
                    "unknown argument {arg:?}\nusage: eex-gateway import-plex [PATH] \
                     [--plex-user \"PLEX NAME=MEMBER\"]... [--dry-run | --yes] \
                     [--plex-old-positions]"
                ));
            }
            o.path = Some(arg.into());
        }
        Ok(o)
    }
}

pub struct Paths {
    pub server_db: PathBuf,
    pub media_db: PathBuf,
    pub backups: PathBuf,
}

impl Paths {
    /// As the services read them (`Config`'s variables and defaults).
    pub fn from_env() -> Self {
        let get = |key: &str, default: &str| {
            std::env::var_os(key)
                .filter(|v| !v.is_empty())
                .map_or_else(|| default.into(), PathBuf::from)
        };
        Paths {
            server_db: get("SERVER_DB_PATH", "./data/server.db"),
            media_db: get("MEDIA_DB_PATH", "./data/media.db"),
            backups: get("DB_BACKUP_DIR", "./data/backups"),
        }
    }
}

/// `ADMIN_SUBS`, as the server reads it.
pub fn admin_subs_from_env() -> Vec<String> {
    std::env::var("ADMIN_SUBS")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Run the command on a terminal (or, with none, up to the question).
pub async fn run_cli(paths: &Paths, opts: &Options) -> Result<(), String> {
    use std::io::IsTerminal;
    let ask = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut confirm = || {
        if !ask {
            return false;
        }
        print!("\nImport this now? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    };
    let admins = admin_subs_from_env();
    run(paths, &admins, opts, &mut std::io::stdout(), &mut confirm).await
}

#[derive(Debug, Clone)]
struct Member {
    sub: String,
    name: String,
    /// Other spellings accepted on the command line.
    names: Vec<String>,
}

pub async fn run(
    paths: &Paths,
    admin_subs: &[String],
    opts: &Options,
    out: &mut (dyn Write + Send),
    confirm: &mut (dyn FnMut() -> bool + Send),
) -> Result<(), String> {
    let sql = |e: sqlx::Error| format!("Emerald's database: {e}");
    let say = |out: &mut (dyn Write + Send), text: String| {
        out.write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|e| e.to_string())
    };

    for db in [&paths.server_db, &paths.media_db] {
        if !db.is_file() {
            return Err(format!(
                "no Emerald database at {}. Start the server once first, and run this with the \
                 same data folder.",
                db.display()
            ));
        }
    }
    let (members, owner) = members(&paths.server_db, admin_subs).await?;
    let mut conn = SqliteConnectOptions::new()
        .filename(&paths.media_db)
        .busy_timeout(Duration::from_secs(30))
        .connect()
        .await
        .map_err(sql)?;
    let schema: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")
        .fetch_one(&mut conn)
        .await
        .map_err(sql)?;
    if schema != media_core::SCHEMA_VERSION {
        return Err(format!(
            "this program and the server's database are of different versions ({} and {schema}). \
             Start the server with this version once, then run this again.",
            media_core::SCHEMA_VERSION
        ));
    }

    let plex_db = match &opts.path {
        Some(path) => source::find_db(path)?,
        None => source::default_locations()
            .iter()
            .filter(|p| p.exists())
            .find_map(|p| source::find_db(p).ok())
            .ok_or(
                "Plex was not found in its usual places. Say where it is:\n  \
                 --import-plex \"/path/to/Plex Media Server\"",
            )?,
    };
    say(
        out,
        format!(
            "Plex     {}\nEmerald  {}\nReading (Plex's files are only read, never changed)...\n",
            plex_db.display(),
            paths.media_db.display()
        ),
    )?;
    let work = match paths.media_db.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let plex = source::read(&plex_db, work).await?;
    let library = matching::Library::load(&mut conn).await.map_err(sql)?;
    let matcher = matching::Matcher::new(&plex, &library);

    // Who is who.
    let accounts = Accounts::new(&plex);
    let chosen = accounts.assign(&opts.users, &members)?;
    let mut pairs: Vec<(i64, &Member)> = Vec::new();
    let mut text = String::from("\nWhose history goes to whom\n");
    let mut waiting = 0;
    for (id, titles) in &accounts.with_history {
        let name = accounts.name(*id);
        let to = match chosen.get(id) {
            Some(to) => to.as_ref(),
            None if *id == PLEX_OWNER => Some(owner.as_ref().map_err(|names| {
                format!(
                    "this server has no single owner to give {name}'s history to ({names}). Say \
                     who it is: --plex-user \"{}=MEMBER\"",
                    accounts.selector(*id)
                )
            })?),
            None => {
                let _ = writeln!(text, "  {name}: {} -> nobody yet", count(*titles, "title"));
                let same = members.iter().find(|m| m.sub == format!("plex:{id}"));
                let who = same.map_or("MEMBER", |m| m.name.as_str());
                let _ = writeln!(
                    text,
                    "      {}To import it add  --plex-user \"{}={who}\"",
                    same.map_or(String::new(), |m| format!(
                        "{} signs in here with that Plex account. ",
                        m.name
                    )),
                    accounts.selector(*id)
                );
                waiting += 1;
                continue;
            }
        };
        let Some(member) = to else {
            let _ = writeln!(text, "  {name}: left out, as asked");
            continue;
        };
        if let Some((other, _)) = pairs.iter().find(|(_, m)| m.sub == member.sub) {
            return Err(format!(
                "{} and {name} would both go to {}: two people's histories are not mixed. Give \
                 each its own member, or leave one out with --plex-user \"{}=none\"",
                accounts.name(*other),
                member.name,
                accounts.selector(*id)
            ));
        }
        let _ = writeln!(
            text,
            "  {name}: {} -> {}{}",
            count(*titles, "title"),
            member.name,
            if *id == PLEX_OWNER && !chosen.contains_key(id) {
                " (the owner of each server; --plex-user changes it)"
            } else {
                ""
            }
        );
        pairs.push((*id, member));
    }
    if accounts.with_history.is_empty() {
        text.push_str("  nobody has watched anything in this Plex library\n");
    }
    if waiting > 0 {
        let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
        let _ = writeln!(text, "  Members here: {}", names.join(", "));
    }
    say(out, text)?;

    // What it comes to.
    let settings = import::Options {
        now: Utc::now(),
        old_positions: opts.old_positions,
    };
    let mut writes = 0;
    let mut report = String::new();
    let mut histories = Vec::new();
    for (id, member) in &pairs {
        let history = import::history(&plex, &matcher, *id);
        let sum = import::preview_watch(&mut conn, &member.sub, &history, &settings)
            .await
            .map_err(sql)?;
        writes += sum.writes();
        let mut text = watch_text(&member.name, &history, &sum);
        misses_text(&mut text, &history.misses, Some(SHOWN));
        say(out, text)?;
        if !history.misses.is_empty() {
            let _ = writeln!(report, "\n{}: not found here", member.name);
            misses_text(&mut report, &history.misses, None);
        }
        histories.push((*member, history));
    }
    let collections = import::collections(&plex, &matcher);
    let changes = import::preview_collections(&mut conn, &collections)
        .await
        .map_err(sql)?;
    writes += changes.iter().map(|c| c.added).sum::<usize>();
    let maker = match (&owner, pairs.iter().find(|(id, _)| *id == PLEX_OWNER)) {
        (_, Some((_, member))) => Some(*member),
        (Ok(owner), None) => Some(owner),
        (Err(_), None) => None,
    };
    if !collections.is_empty() {
        let mut text = String::from("\nCollections\n");
        for (c, change) in collections.iter().zip(&changes) {
            let _ = writeln!(text, "  {}", collection_text(c, change));
            misses_text(&mut text, &c.misses, Some(3));
            if !c.misses.is_empty() {
                let _ = writeln!(report, "\nCollection {}: not found here", c.name);
                misses_text(&mut report, &c.misses, None);
            }
        }
        say(out, text)?;
    }
    if !report.is_empty() {
        let file = work.join("plex-import-report.txt");
        let line = match write_private(&file, report.trim_start()) {
            Ok(()) => format!("\nEvery title not found: {}\n", file.display()),
            Err(e) => format!("\n(could not write {}: {e})\n", file.display()),
        };
        say(out, line)?;
    }

    if writes == 0 {
        // Nothing to write but the note of what was compared, so a title marked
        // unwatched here later is not brought back by a later run.
        if opts.yes && !opts.dry_run {
            for (member, history) in &histories {
                import::apply_watch(
                    &mut conn,
                    &member.sub,
                    history,
                    &library.durations,
                    &settings,
                )
                .await
                .map_err(sql)?;
            }
            import::apply_collections(&mut conn, "", &collections, Utc::now())
                .await
                .map_err(sql)?;
        }
        return say(out, "\nNothing to import: nothing here changes.\n".into());
    }
    if opts.dry_run || !(opts.yes || confirm()) {
        return say(
            out,
            "\nNothing was changed. To import this, run the same command with --yes\n".into(),
        );
    }
    let maker = maker.ok_or_else(|| {
        format!(
            "this server has no single owner to keep the collections; say which member the Plex \
             owner is: --plex-user \"{}=MEMBER\"",
            accounts.selector(PLEX_OWNER)
        )
    });
    if changes.iter().any(|c| c.made) {
        maker.as_ref().map_err(Clone::clone)?;
    }

    // For real. First prove media.db can be written, then back it up.
    let probe = async {
        let tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        tx.rollback().await
    };
    probe.await.map_err(|e| {
        format!(
            "cannot write to {}: {e}. Nothing was changed.",
            paths.media_db.display()
        )
    })?;
    let backup = back_up(&mut conn, paths, work).await?;
    say(
        out,
        format!("\nBackup of your library: {}\n", backup.display()),
    )?;
    let mut done: Vec<String> = Vec::new();
    let stopped = |what: &str, done: &[String], e: sqlx::Error| {
        format!(
            "{what} could not be written and is unchanged: {e}.\n  Already imported: {}. Run this \
             again to finish.",
            if done.is_empty() {
                "nothing".into()
            } else {
                done.join(", ")
            }
        )
    };
    for (member, history) in &histories {
        let what = format!("{}'s history", member.name);
        let sum = import::apply_watch(
            &mut conn,
            &member.sub,
            history,
            &library.durations,
            &settings,
        )
        .await
        .map_err(|e| stopped(&what, &done, e))?;
        say(
            out,
            format!(
                "{}: {} marked watched, {} to resume\n",
                member.name, sum.watched, sum.resume
            ),
        )?;
        done.push(what);
    }
    if let (Ok(maker), false) = (maker, collections.is_empty()) {
        let made = import::apply_collections(&mut conn, &maker.sub, &collections, Utc::now())
            .await
            .map_err(|e| stopped("the collections", &done, e))?;
        say(
            out,
            format!(
                "Collections: {} made, {} added\n",
                made.iter().filter(|c| c.made).count(),
                count(made.iter().map(|c| c.added).sum(), "title")
            ),
        )?;
    }
    let _ = conn.close().await;
    say(
        out,
        "Done. Reload Emerald to see it. Running this again is safe: it only adds what is new.\n"
            .into(),
    )
}

/// The active members, and the owner (or, when there is no single one, why).
async fn members(
    server_db: &Path,
    admin_subs: &[String],
) -> Result<(Vec<Member>, Result<Member, String>), String> {
    let err = |e: sqlx::Error| format!("cannot read {}: {e}", server_db.display());
    let mut conn = SqliteConnectOptions::new()
        .filename(server_db)
        .read_only(true)
        .busy_timeout(Duration::from_secs(5))
        .connect()
        .await
        .map_err(err)?;
    type Row = (
        String,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT m.sub, m.display_name, m.role, m.invited_by, a.username \
         FROM members m LEFT JOIN local_accounts a ON a.sub = m.sub \
         WHERE m.revoked_at IS NULL ORDER BY m.joined_at, m.sub",
    )
    .fetch_all(&mut conn)
    .await
    .map_err(err)?;
    let _ = conn.close().await;
    let mut members = Vec::new();
    let mut first_admins = Vec::new();
    for (sub, display, role, invited_by, username) in rows {
        let names: Vec<String> = display.into_iter().chain(username).collect();
        if role == "admin" && invited_by.is_none() {
            first_admins.push(sub.clone());
        }
        members.push(Member {
            name: names.first().cloned().unwrap_or_else(|| sub.clone()),
            names,
            sub,
        });
    }
    // An owner by ADMIN_SUBS who has not signed in yet has no row.
    for sub in admin_subs {
        if !members.iter().any(|m| m.sub == *sub) {
            members.push(Member {
                sub: sub.clone(),
                name: sub.clone(),
                names: Vec::new(),
            });
        }
    }
    if members.is_empty() {
        return Err(
            "this server has no owner yet. Open it in a browser, enter the claim code and choose \
             your name; then run this again."
                .into(),
        );
    }
    let owners = if admin_subs.is_empty() {
        &first_admins[..]
    } else {
        admin_subs
    };
    let mut found: Vec<&Member> = members.iter().filter(|m| owners.contains(&m.sub)).collect();
    let owner = match found.len() {
        1 => Ok(found.remove(0).clone()),
        0 => Err("none is marked as owner".into()),
        _ => Err(found
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")),
    };
    Ok((members, owner))
}

struct Accounts {
    names: BTreeMap<i64, String>,
    with_history: Vec<(i64, usize)>,
}

impl Accounts {
    fn new(plex: &source::PlexLibrary) -> Self {
        let mut names: BTreeMap<i64, String> = plex
            .accounts
            .iter()
            .map(|(id, name)| (*id, name.trim().to_string()))
            .collect();
        let mut with_history = Vec::new();
        for (id, name, titles) in import::accounts(plex) {
            names.entry(id).or_insert(name);
            with_history.push((id, titles));
        }
        Accounts {
            names,
            with_history,
        }
    }

    fn name(&self, id: i64) -> String {
        let role = if id == PLEX_OWNER { ", Plex owner" } else { "" };
        match self.names.get(&id).filter(|n| !n.is_empty()) {
            Some(name) => format!("{name} (Plex account {id}{role})"),
            None => format!("Plex account {id}{role}"),
        }
    }

    /// What names this account, and no other, on the command line.
    fn selector(&self, id: i64) -> String {
        match self.names.get(&id) {
            Some(name) if !name.is_empty() && self.find(name) == vec![id] => name.clone(),
            _ => id.to_string(),
        }
    }

    fn find(&self, name: &str) -> Vec<i64> {
        let by_name: Vec<i64> = self
            .names
            .iter()
            .filter(|(_, n)| n.to_lowercase() == name.to_lowercase())
            .map(|(id, _)| *id)
            .collect();
        match name.parse::<i64>() {
            Ok(id) if by_name.is_empty() && self.names.contains_key(&id) => vec![id],
            _ => by_name,
        }
    }

    /// The `--plex-user` pairs; None is "leave out".
    fn assign(
        &self,
        users: &[String],
        members: &[Member],
    ) -> Result<HashMap<i64, Option<Member>>, String> {
        let mut out = HashMap::new();
        for pair in users {
            let (plex, member) = pair
                .rsplit_once('=')
                .map(|(a, b)| (a.trim(), b.trim()))
                .filter(|(a, b)| !a.is_empty() && !b.is_empty())
                .ok_or_else(|| format!("--plex-user {pair:?}: write it as \"PLEX NAME=MEMBER\""))?;
            let list = |ids: &mut dyn Iterator<Item = &i64>| {
                ids.map(|id| format!("    {}", self.name(*id)))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let id = match self.find(plex)[..] {
                [id] => id,
                [] => {
                    return Err(format!(
                        "--plex-user: no Plex account is called {plex:?}. These have history:\n{}",
                        list(&mut self.with_history.iter().map(|(id, _)| id))
                    ));
                }
                ref several => {
                    return Err(format!(
                        "--plex-user: {plex:?} names more than one Plex account; use the number:\n{}",
                        list(&mut several.iter())
                    ));
                }
            };
            let to = if member.eq_ignore_ascii_case("none") {
                None
            } else {
                let found: Vec<&Member> = match members.iter().find(|m| m.sub == member) {
                    Some(m) => vec![m],
                    None => members
                        .iter()
                        .filter(|m| {
                            m.names
                                .iter()
                                .any(|n| n.to_lowercase() == member.to_lowercase())
                        })
                        .collect(),
                };
                let list = members
                    .iter()
                    .map(|m| format!("    {} ({})", m.name, m.sub))
                    .collect::<Vec<_>>()
                    .join("\n");
                match found[..] {
                    [one] => Some(one.clone()),
                    [] => {
                        return Err(format!(
                            "--plex-user: nobody here is called {member:?}. Members:\n{list}"
                        ));
                    }
                    _ => {
                        return Err(format!(
                            "--plex-user: more than one member is called {member:?}; use the text \
                             in brackets:\n{list}"
                        ));
                    }
                }
            };
            if out.insert(id, to).is_some() {
                return Err(format!("--plex-user: {} is named twice", self.name(id)));
            }
        }
        Ok(out)
    }
}

async fn back_up(
    conn: &mut SqliteConnection,
    paths: &Paths,
    work: &Path,
) -> Result<PathBuf, String> {
    const PREFIX: &str = "pre-plex-import";
    let now = Utc::now();
    use media_core::backup::snapshot;
    let first = match snapshot(conn, &paths.backups, PREFIX, BACKUPS_KEPT, now).await {
        Ok(file) => return Ok(file),
        Err(e) => e,
    };
    // The backup folder can belong to another service's user.
    snapshot(conn, &work.join("backups"), PREFIX, BACKUPS_KEPT, now)
        .await
        .map_err(|e| format!("the backup failed, so nothing was changed: {first}; then {e}"))
}

fn write_private(file: &Path, text: &str) -> std::io::Result<()> {
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    open.open(file)?.write_all(text.as_bytes())
}

fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

fn watch_text(name: &str, h: &import::History, sum: &import::WatchChanges) -> String {
    let mut t = format!("\n{name}\n");
    let _ = writeln!(
        t,
        "  {} watched or started in Plex, {} found here",
        count(h.titles, "title"),
        h.found()
    );
    let how: Vec<String> = [
        (h.by_id, "by TMDB, TheTVDB or IMDb id"),
        (h.by_file, "by the same file"),
        (
            h.by_number,
            "by episode number in a show found by its files",
        ),
        (h.by_title, "by title and year"),
    ]
    .iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, how)| format!("{n} {how}"))
    .collect();
    if !how.is_empty() {
        let _ = writeln!(t, "      {}", how.join(", "));
    }
    let _ = writeln!(
        t,
        "  To import: {} to mark watched, {} to resume where Plex left off",
        sum.watched, sum.resume
    );
    for (n, what) in [
        (
            sum.already,
            "imported by an earlier run and not played in Plex since",
        ),
        (
            sum.kept,
            "left as they are: Emerald has the same or something newer",
        ),
        (
            sum.old_positions,
            "half-played more than 16 weeks ago, left out (--plex-old-positions brings them)",
        ),
        (
            h.rewatching,
            "watched and now being watched again: they arrive as watched",
        ),
        (
            h.undated,
            "with no date in Plex: they get the date the title was added",
        ),
        (
            h.repeated,
            "played more than once: Emerald has no play counter, so the count stays behind",
        ),
    ] {
        if n > 0 {
            let _ = writeln!(t, "      {n} {what}");
        }
    }
    let missing = h.titles - h.found();
    if missing > 0 {
        let _ = writeln!(t, "  Not found here: {missing}");
    }
    t
}

fn collection_text(c: &import::Matched, change: &import::CollectionChange) -> String {
    let what = if c.titles == 0 {
        "no titles listed in Plex (empty, or a smart collection, which is a rule)".into()
    } else if change.gone_here {
        "imported before and since deleted or renamed here: left alone".into()
    } else {
        let to = match (change.made, change.added) {
            (true, n) => format!("new, {n} to add"),
            (false, 0) if c.found() == 0 => "not made: none of its titles is here".into(),
            (false, 0) => "nothing to add".into(),
            (false, n) => format!("already here, {n} to add"),
        };
        format!(
            "{} in Plex, {} found here; {to}",
            count(c.titles, "title"),
            c.found()
        )
    };
    format!("{}: {what}", c.name)
}

/// The unmatched titles by reason, a show's episodes on one line.
fn misses_text(t: &mut String, misses: &import::Misses, limit: Option<usize>) {
    for (miss, labels) in misses {
        let _ = writeln!(t, "    {} {}:", labels.len(), miss.explain());
        // Title and year, to season and episode numbers.
        type Titles<'a> = BTreeMap<(&'a str, Option<i64>), Vec<(i64, i64)>>;
        let mut titles = Titles::new();
        for l in labels {
            titles
                .entry((&l.title, l.year))
                .or_default()
                .extend(l.number);
        }
        for ((title, year), numbers) in titles.iter().take(limit.unwrap_or(usize::MAX)) {
            let _ = write!(t, "      {title}");
            if let Some(year) = year {
                let _ = write!(t, " ({year})");
            }
            match numbers.len() {
                0 => {}
                n if limit.is_some() && n > 3 => {
                    let _ = write!(t, ": {n} episodes");
                }
                _ => {
                    let list: Vec<String> = numbers
                        .iter()
                        .map(|(s, e)| format!("S{s:02}E{e:02}"))
                        .collect();
                    let _ = write!(t, ": {}", list.join(" "));
                }
            }
            t.push('\n');
        }
        let more = titles.len().saturating_sub(limit.unwrap_or(usize::MAX));
        if more > 0 {
            let _ = writeln!(t, "      and {more} more");
        }
    }
}

#[cfg(test)]
mod tests;
