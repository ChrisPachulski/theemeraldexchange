//! Finding and reading a Plex library database.
//!
//! Plex's own files are opened for reading and nothing else: no SQLite
//! connection ever touches them, so no lock is taken and no `-wal`/`-shm` file
//! is made or removed beside them. The database and its write-ahead log are
//! copied into a private folder and only that copy is opened.
//!
//! Plex builds its SQLite with a collation (`icu_root`) and a full-text
//! tokenizer (`collating`) that stock SQLite lacks. Both only matter to an
//! index or a virtual table that uses them, so every query here reads plain
//! columns by table scan (`NOT INDEXED`) and never sorts by a text column.
//!
//! The schema has grown over the years: a column that is missing reads as
//! NULL, and only the tables nothing works without are required.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, SqliteConnection};

pub const DB_NAME: &str = "com.plexapp.plugins.library.db";

/// An identity outside both servers. Old agents write it into the guid
/// (`com.plexapp.agents.imdb://tt0111161?lang=en`), the current ones into tags
/// of type 314 (`imdb://tt0111161`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Id {
    Tmdb(i64),
    Tvdb(i64),
    Imdb(String),
}

/// What a guid says by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guid {
    pub id: Id,
    /// Season and episode, for an old agent's episode guid.
    pub episode: Option<(i64, i64)>,
    /// The agent numbers episodes by DVD release, unlike the files' names.
    pub dvd_order: bool,
}

pub const MOVIE: i64 = 1;
pub const SHOW: i64 = 2;
pub const SEASON: i64 = 3;
pub const EPISODE: i64 = 4;
const COLLECTION: i64 = 18;

#[derive(Debug, Clone)]
pub struct PlexFile {
    pub path: String,
    pub size: Option<i64>,
    /// How many trailing parts of the path lie below the Plex library folder;
    /// None when no library folder contains the file.
    pub below_root: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct Item {
    pub kind: i64,
    pub section: Option<i64>,
    pub parent: Option<i64>,
    pub guid: String,
    /// The item's own outside ids. For an episode these name the episode, not
    /// its show.
    pub ids: HashSet<Id>,
    pub title: String,
    pub original_title: Option<String>,
    pub title_sort: Option<String>,
    pub year: Option<i64>,
    pub index: Option<i64>,
    pub released: Option<i64>,
    pub added: Option<i64>,
    pub files: Vec<PlexFile>,
}

/// One account's state of one title (a `metadata_item_settings` row).
#[derive(Debug, Clone)]
pub struct Setting {
    pub account: i64,
    pub guid: String,
    pub views: i64,
    pub offset_ms: i64,
    pub at: Option<i64>,
}

/// The newest `metadata_item_views` row of an account and guid.
#[derive(Debug, Clone)]
pub struct View {
    pub kind: i64,
    pub at: Option<i64>,
    pub title: Option<String>,
    pub show_title: Option<String>,
    pub show_guid: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub released: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Collection {
    pub name: String,
    /// Members in the order Plex shows them.
    pub items: Vec<i64>,
}

#[derive(Debug, Default)]
pub struct PlexLibrary {
    /// Account id to name (possibly empty).
    pub accounts: HashMap<i64, String>,
    pub items: HashMap<i64, Item>,
    /// Songs, photos and clips: known, and not Emerald's business.
    pub other_guids: HashSet<String>,
    pub settings: Vec<Setting>,
    /// By (account, guid); only those a setting needs (undated, or its title
    /// is no longer in the Plex library).
    pub views: HashMap<(i64, String), View>,
    /// Same-named collections of different Plex libraries are one.
    pub collections: Vec<Collection>,
}

/// The external id (and episode number) an agent guid carries. None for
/// `plex://`, `local://` and agents whose ids Emerald does not hold.
pub fn parse_guid(guid: &str) -> Option<Guid> {
    let (scheme, rest) = guid.split_once("://")?;
    let agent = scheme.rsplit('.').next()?.to_ascii_lowercase();
    let rest = rest.split(['?', '#']).next()?;
    let mut parts = rest.split('/');
    let raw = parts.next()?.trim();
    let number = |s: &str| s.parse::<i64>().ok().filter(|n| *n > 0);
    let mut dvd_order = false;
    let id = match agent.as_str() {
        "imdb" => Id::Imdb(imdb(raw)?),
        "tmdb" | "themoviedb" => Id::Tmdb(number(raw)?),
        "tvdb" | "thetvdb" => Id::Tvdb(number(raw)?),
        "thetvdbdvdorder" => {
            dvd_order = true;
            Id::Tvdb(number(raw)?)
        }
        // The HAMA anime agent; only its plain TheTVDB mode numbers episodes
        // as TheTVDB does.
        "hama" => Id::Tvdb(number(raw.strip_prefix("tvdb-")?)?),
        _ => return None,
    };
    let season = parts.next().and_then(|s| s.parse::<i64>().ok());
    let episode = parts.next().and_then(|s| s.parse::<i64>().ok());
    Some(Guid {
        id,
        episode: season.zip(episode),
        dvd_order,
    })
}

fn imdb(raw: &str) -> Option<String> {
    let digits = raw.strip_prefix("tt")?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| raw.to_string())
}

// ── finding the file ──

/// Where Plex keeps its data folder by default on this machine.
pub fn default_locations() -> Vec<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        return var("LOCALAPPDATA")
            .map(|p| p.join("Plex Media Server"))
            .into_iter()
            .collect();
    }
    let mut out: Vec<PathBuf> = var("PLEX_HOME").into_iter().collect();
    if let Some(home) = var("HOME") {
        out.push(home.join("Library/Application Support/Plex Media Server"));
    }
    out.extend(
        [
            "/plex",
            "/var/lib/plexmediaserver",
            "/var/snap/plexmediaserver/common",
            "/volume1/PlexMediaServer/AppData",
            "/volume1/Plex",
            "/share/CACHEDEV1_DATA/.qpkg/PlexMediaServer",
            "/mnt/user/appdata/plex",
            "/mnt/user/appdata/Plex-Media-Server",
            "/usr/local/plexdata",
        ]
        .map(PathBuf::from),
    );
    out
}

/// The library database at `given`: the file itself, or the one inside a Plex
/// data folder (or a folder that holds one) laid out as on Linux, macOS,
/// Windows, a NAS or in a container.
pub fn find_db(given: &Path) -> Result<PathBuf, String> {
    let meta = std::fs::metadata(given).map_err(|e| cannot_read(given, &e))?;
    if !meta.is_dir() {
        return Ok(given.to_path_buf());
    }
    const DATABASES: &str = "Plug-in Support/Databases";
    const SERVER: &str = "Plex Media Server";
    let below = [
        String::new(),
        "Databases".into(),
        DATABASES.into(),
        format!("{SERVER}/{DATABASES}"),
        format!("Application Support/{SERVER}/{DATABASES}"),
        format!("Library/{SERVER}/{DATABASES}"),
        format!("Library/Application Support/{SERVER}/{DATABASES}"),
        format!("AppData/{SERVER}/{DATABASES}"),
        format!("config/Library/Application Support/{SERVER}/{DATABASES}"),
    ];
    for dir in &below {
        let file = given.join(dir).join(DB_NAME);
        if file.is_file() {
            return Ok(file);
        }
    }
    let (mut found, mut denied) = (Vec::new(), None);
    walk(given, 0, &mut 20_000, &mut found, &mut denied);
    match (found.len(), denied) {
        (1, _) => Ok(found.remove(0)),
        (0, Some(dir)) => Err(cannot_read(
            &dir,
            &std::io::ErrorKind::PermissionDenied.into(),
        )),
        (0, None) => Err(format!(
            "no Plex database under {}.\n  Give the folder named \"Plex Media Server\", or the file \
             {DB_NAME} itself\n  (it lives in \"{SERVER}/{DATABASES}\").",
            given.display()
        )),
        _ => Err(format!(
            "{} holds more than one Plex database; give the one to import:\n{}",
            given.display(),
            found
                .iter()
                .map(|p| format!("    {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n")
        )),
    }
}

fn cannot_read(path: &Path, e: &std::io::Error) -> String {
    let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
        format!(
            "\n  This program's user may not read it. Copy {DB_NAME}\n  (and the \
             -wal file beside it, if there is one) somewhere it can, and give that copy."
        )
    } else {
        String::new()
    };
    format!("cannot read {}: {e}{hint}", path.display())
}

/// Bounded search for layouts not listed above. The folders Plex fills with
/// artwork and previews are skipped: they hold hundreds of thousands of files.
fn walk(
    dir: &Path,
    depth: usize,
    budget: &mut usize,
    found: &mut Vec<PathBuf>,
    denied: &mut Option<PathBuf>,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                denied.get_or_insert_with(|| dir.to_path_buf());
            }
            return;
        }
    };
    for entry in entries.flatten() {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        if kind.is_file() && name == DB_NAME {
            found.push(entry.path());
        } else if kind.is_dir()
            && depth < 7
            && !["Metadata", "Media", "Cache", "Logs", "Plug-ins", "Codecs"]
                .iter()
                .any(|skip| name == *skip)
        {
            walk(&entry.path(), depth + 1, budget, found, denied);
        }
    }
}

// ── copying it ──

fn beside(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// What tells whether the database moved while it was copied.
#[derive(PartialEq)]
struct Mark {
    /// The log's generation (its header's salts). While it stays the same,
    /// every page changed since is still in the log, so a copy of the database
    /// file followed by a copy of the log is one consistent moment.
    wal: Option<[u8; 8]>,
    /// Length and time of the database and of a rollback journal; compared
    /// only without a log.
    files: [Option<(u64, SystemTime)>; 2],
}

fn mark(db: &Path) -> std::io::Result<Mark> {
    let mut wal = None;
    match std::fs::File::open(beside(db, "-wal")) {
        Ok(mut f) => {
            let mut head = [0u8; 32];
            if f.read_exact(&mut head).is_ok() {
                wal = head[16..24].try_into().ok();
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let stat = |p: &Path| {
        let m = std::fs::metadata(p).ok()?;
        Some((m.len(), m.modified().ok()?))
    };
    Ok(Mark {
        files: if wal.is_some() {
            [None, None]
        } else {
            [stat(db), stat(&beside(db, "-journal"))]
        },
        wal,
    })
}

fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut src = std::fs::File::open(from)?;
    // Not fs::copy: it would carry a read-only mode over to the copy.
    let mut dst = std::fs::File::create(to)?;
    std::io::copy(&mut src, &mut dst)?;
    Ok(())
}

/// Copy a database that may be in use into `dir`, retrying while Plex starts a
/// new log underneath.
fn copy_db(db: &Path, dir: &Path) -> Result<PathBuf, String> {
    let to = dir.join("plex.db");
    let fail = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound => cannot_read(db, &e),
        _ => format!(
            "cannot copy the Plex database {} into {}: {e}",
            db.display(),
            dir.display()
        ),
    };
    for attempt in 0..5u32 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(400 * u64::from(attempt)));
        }
        let before = mark(db).map_err(fail)?;
        copy_file(db, &to).map_err(fail)?;
        // The journal too: one left by a crash is rolled back in the copy.
        for suffix in ["-wal", "-journal"] {
            match copy_file(&beside(db, suffix), &beside(&to, suffix)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let _ = std::fs::remove_file(beside(&to, suffix));
                }
                Err(e) => return Err(fail(e)),
            }
        }
        if mark(db).map_err(fail)? == before {
            return Ok(to);
        }
    }
    Err(format!(
        "Plex kept writing to its database while it was being copied. Stop Plex for a minute and \
         run this again,\n  or give one of Plex's own backups in {} (their names end in a date).",
        db.parent().unwrap_or(db).display()
    ))
}

/// A private folder, removed when dropped.
struct Scratch(PathBuf);

const SCRATCH: &str = "plex-import-tmp-";

impl Scratch {
    fn new(parent: &Path) -> Result<Self, String> {
        // One a killed run left behind.
        for old in std::fs::read_dir(parent).into_iter().flatten().flatten() {
            let stale = old.file_name().to_string_lossy().starts_with(SCRATCH)
                && old
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() > 3600));
            if stale {
                let _ = std::fs::remove_dir_all(old.path());
            }
        }
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = parent.join(format!("{SCRATCH}{}-{nanos}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).map_err(|e| {
            format!(
                "cannot write in {}, where Emerald's library is kept: {e}. Run this as the user \
                 the server runs as.",
                parent.display()
            )
        })?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ── reading the copy ──

/// Copy `db` into a private folder under `work`, read it, delete the copy.
pub async fn read(db: &Path, work: &Path) -> Result<PlexLibrary, String> {
    let scratch = Scratch::new(work)?;
    let (from, dir) = (db.to_path_buf(), scratch.0.clone());
    let copy = tokio::task::spawn_blocking(move || copy_db(&from, &dir))
        .await
        .map_err(|e| e.to_string())??;
    let read = async {
        let mut conn = SqliteConnectOptions::new()
            .filename(&copy)
            .connect()
            .await?;
        let lib = load(&mut conn).await;
        let _ = conn.close().await;
        lib
    };
    read.await.map_err(|e| match e {
        ReadError::NotPlex(what) => format!(
            "{} is not a Plex library database ({what}).\n  The right file is named {DB_NAME}.",
            db.display()
        ),
        ReadError::Sql(e) => format!(
            "the Plex database {} is damaged or incomplete: {e}.\n  Nothing was imported. Plex \
             keeps backups beside it, named {DB_NAME}-<date>: give one of those instead.",
            db.display()
        ),
    })
}

enum ReadError {
    NotPlex(String),
    Sql(sqlx::Error),
}

impl From<sqlx::Error> for ReadError {
    fn from(e: sqlx::Error) -> Self {
        // SQLITE_NOTADB: not a database at all, rather than a broken one.
        match e.as_database_error().and_then(|d| d.code()) {
            Some(code) if code == "26" => ReadError::NotPlex("it is not a database".into()),
            _ => ReadError::Sql(e),
        }
    }
}

/// The columns each table has, lowercased.
struct Schema(HashMap<String, HashSet<String>>);

impl Schema {
    async fn load(conn: &mut SqliteConnection) -> Result<Self, sqlx::Error> {
        let mut tables = HashMap::new();
        for table in [
            "accounts",
            "media_items",
            "media_parts",
            "metadata_item_settings",
            "metadata_item_views",
            "metadata_items",
            "section_locations",
            "taggings",
            "tags",
        ] {
            let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
                .bind(table)
                .fetch_all(&mut *conn)
                .await?;
            if !columns.is_empty() {
                let columns = columns.iter().map(|c| c.to_ascii_lowercase()).collect();
                tables.insert(table.to_string(), columns);
            }
        }
        Ok(Schema(tables))
    }

    fn has(&self, table: &str, column: &str) -> bool {
        self.0.get(table).is_some_and(|c| c.contains(column))
    }

    /// `alias."column"`, or NULL where this Plex version has no such column.
    fn col(&self, table: &str, alias: &str, column: &str) -> String {
        if self.has(table, column) {
            format!("{alias}.\"{column}\"")
        } else {
            "NULL".into()
        }
    }

    fn int(&self, table: &str, alias: &str, column: &str) -> String {
        format!("CAST({} AS INTEGER)", self.col(table, alias, column))
    }

    /// As bytes: a file name in an odd encoding must not stop the import, and
    /// a date is an integer or a text depending on the Plex version.
    fn text(&self, table: &str, alias: &str, column: &str) -> String {
        format!(
            "CAST(CAST({} AS TEXT) AS BLOB)",
            self.col(table, alias, column)
        )
    }
}

type Text = Option<Vec<u8>>;

fn text(raw: Text) -> Option<String> {
    let s = String::from_utf8_lossy(&raw?).into_owned();
    (!s.trim().is_empty()).then_some(s)
}

/// Unix seconds from either of Plex's date forms: a number, or (before 2021)
/// `2014-03-09 21:04:11` in UTC. Zero and negative mean no date.
fn when(raw: Text) -> Option<i64> {
    let s = text(raw)?;
    let s = s.trim();
    let secs = s.parse::<i64>().ok().or_else(|| {
        use chrono::{NaiveDate, NaiveDateTime};
        ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"]
            .iter()
            .find_map(|f| NaiveDateTime::parse_from_str(s.trim_end_matches('Z'), f).ok())
            .or_else(|| {
                NaiveDate::parse_from_str(s, "%Y-%m-%d")
                    .ok()?
                    .and_hms_opt(0, 0, 0)
            })
            .map(|t| t.and_utc().timestamp())
    })?;
    // The range chrono (and a calendar) can print; milliseconds are not used.
    (1..=253_402_300_799).contains(&secs).then_some(secs)
}

async fn load(conn: &mut SqliteConnection) -> Result<PlexLibrary, ReadError> {
    let s = Schema::load(conn).await?;
    for (table, column) in [
        ("metadata_items", "guid"),
        ("metadata_items", "metadata_type"),
        ("metadata_item_settings", "guid"),
        ("metadata_item_settings", "account_id"),
    ] {
        if !s.has(table, column) {
            return Err(ReadError::NotPlex(format!("no {table}.{column}")));
        }
    }
    let mut lib = PlexLibrary::default();

    if s.has("accounts", "id") {
        let sql = format!(
            "SELECT {}, {} FROM accounts a NOT INDEXED",
            s.int("accounts", "a", "id"),
            s.text("accounts", "a", "name")
        );
        let rows: Vec<(i64, Text)> = sqlx::query_as(AssertSqlSafe(sql))
            .fetch_all(&mut *conn)
            .await?;
        for (id, name) in rows {
            lib.accounts.insert(id, text(name).unwrap_or_default());
        }
    }

    let sort_modes = load_items(conn, &s, &mut lib).await?;
    load_files(conn, &s, &mut lib).await?;
    load_tags(conn, &s, &mut lib, sort_modes).await?;
    load_settings(conn, &s, &mut lib).await?;
    Ok(lib)
}

/// A collection row: (id, section, tag id, name, sort order).
type CollectionRow = (i64, Option<i64>, Option<i64>, String, SortMode);

#[derive(Clone, Copy, PartialEq)]
enum SortMode {
    Release,
    Alphabetical,
    Custom,
}

async fn load_items(
    conn: &mut SqliteConnection,
    s: &Schema,
    lib: &mut PlexLibrary,
) -> Result<Vec<CollectionRow>, ReadError> {
    const T: &str = "metadata_items";
    #[derive(sqlx::FromRow)]
    struct Row {
        id: i64,
        kind: i64,
        section: Option<i64>,
        parent: Option<i64>,
        guid: Text,
        title: Text,
        original_title: Text,
        title_sort: Text,
        year: Option<i64>,
        idx: Option<i64>,
        released: Text,
        added: Text,
        deleted: Text,
        extra: Text,
    }
    let sql = format!(
        "SELECT {id} AS id, {kind} AS kind, {section} AS section, {parent} AS parent, \
         {guid} AS guid, {title} AS title, {original} AS original_title, {sort} AS title_sort, \
         {year} AS year, {index} AS idx, {released} AS released, {added} AS added, \
         {deleted} AS deleted, \
         CASE WHEN {kind} = {COLLECTION} THEN {extra} END AS extra \
         FROM metadata_items m NOT INDEXED \
         WHERE m.metadata_type IN ({MOVIE}, {SHOW}, {SEASON}, {EPISODE}, {COLLECTION})",
        id = s.int(T, "m", "id"),
        kind = s.int(T, "m", "metadata_type"),
        section = s.int(T, "m", "library_section_id"),
        parent = s.int(T, "m", "parent_id"),
        guid = s.text(T, "m", "guid"),
        title = s.text(T, "m", "title"),
        original = s.text(T, "m", "original_title"),
        sort = s.text(T, "m", "title_sort"),
        year = s.int(T, "m", "year"),
        index = s.int(T, "m", "index"),
        released = s.text(T, "m", "originally_available_at"),
        added = s.text(T, "m", "added_at"),
        deleted = s.text(T, "m", "deleted_at"),
        extra = s.text(T, "m", "extra_data"),
    );
    let rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(sql))
        .fetch_all(&mut *conn)
        .await?;
    let sql = format!(
        "SELECT {} FROM metadata_items m NOT INDEXED \
         WHERE m.metadata_type NOT IN ({MOVIE}, {SHOW}, {SEASON}, {EPISODE}, {COLLECTION})",
        s.text(T, "m", "guid")
    );
    let others: Vec<(Text,)> = sqlx::query_as(AssertSqlSafe(sql))
        .fetch_all(&mut *conn)
        .await?;
    lib.other_guids = others.into_iter().filter_map(|(g,)| text(g)).collect();
    let mut collections = Vec::new();
    for r in rows {
        if r.kind == COLLECTION {
            if when(r.deleted).is_none()
                && let Some(name) = text(r.title)
            {
                let mode = sort_mode(text(r.extra).as_deref());
                collections.push((r.id, r.section, r.idx, name.trim().to_string(), mode));
            }
            continue;
        }
        let guid = text(r.guid).unwrap_or_default();
        // An old agent's episode guid names the show, not the episode.
        let own = parse_guid(&guid).filter(|_| r.kind == MOVIE || r.kind == SHOW);
        let released = when(r.released);
        lib.items.insert(
            r.id,
            Item {
                kind: r.kind,
                section: r.section,
                parent: r.parent,
                ids: own.map(|g| g.id).into_iter().collect(),
                guid,
                title: text(r.title).unwrap_or_default(),
                original_title: text(r.original_title),
                title_sort: text(r.title_sort),
                year: r.year.filter(|y| *y > 0).or_else(|| year_of(released)),
                index: r.idx,
                released,
                added: when(r.added),
                files: Vec::new(),
            },
        );
    }
    collections.sort_by_key(|c| c.0);
    Ok(collections)
}

pub fn year_of(at: Option<i64>) -> Option<i64> {
    let at = chrono::DateTime::from_timestamp(at?, 0)?;
    Some(i64::from(chrono::Datelike::year(&at)))
}

/// `collectionSort`: 0 release date (Plex's default), 1 alphabetical,
/// 2 custom; written as JSON by recent versions, as a query string before.
fn sort_mode(extra: Option<&str>) -> SortMode {
    let digit = extra.and_then(|e| {
        let rest = &e[e.find("collectionSort")? + "collectionSort".len()..];
        let rest = rest.strip_prefix("%3D").unwrap_or(rest);
        rest.chars().take(5).find(char::is_ascii_digit)
    });
    match digit {
        Some('1') => SortMode::Alphabetical,
        Some('2') => SortMode::Custom,
        _ => SortMode::Release,
    }
}

async fn load_files(
    conn: &mut SqliteConnection,
    s: &Schema,
    lib: &mut PlexLibrary,
) -> Result<(), ReadError> {
    if !(s.has("media_items", "metadata_item_id") && s.has("media_parts", "file")) {
        return Ok(());
    }
    // Library folders by section, as path parts.
    let mut roots: HashMap<Option<i64>, Vec<Vec<String>>> = HashMap::new();
    if s.has("section_locations", "root_path") {
        let sql = format!(
            "SELECT {}, {} FROM section_locations l NOT INDEXED",
            s.int("section_locations", "l", "library_section_id"),
            s.text("section_locations", "l", "root_path")
        );
        let rows: Vec<(Option<i64>, Text)> = sqlx::query_as(AssertSqlSafe(sql))
            .fetch_all(&mut *conn)
            .await?;
        for (section, root) in rows {
            if let Some(root) = text(root) {
                roots.entry(section).or_default().push(path_parts(&root));
            }
        }
    }
    let sql = format!(
        "SELECT CAST(i.metadata_item_id AS INTEGER), {}, {} \
         FROM media_parts p NOT INDEXED JOIN media_items i ON i.id = p.media_item_id \
         WHERE i.metadata_item_id IS NOT NULL",
        s.text("media_parts", "p", "file"),
        s.int("media_parts", "p", "size")
    );
    let rows: Vec<(i64, Text, Option<i64>)> = sqlx::query_as(AssertSqlSafe(sql))
        .fetch_all(&mut *conn)
        .await?;
    for (item, file, size) in rows {
        let (Some(item), Some(path)) = (lib.items.get_mut(&item), text(file)) else {
            continue;
        };
        let parts = path_parts(&path);
        let below_root = roots
            .get(&item.section)
            .into_iter()
            .flatten()
            .filter(|root| parts.len() > root.len() && parts.starts_with(root))
            .map(|root| parts.len() - root.len())
            .min();
        item.files.push(PlexFile {
            path,
            size: size.filter(|n| *n > 0),
            below_root,
        });
    }
    Ok(())
}

/// A path's parts, comparable between two machines: either separator for a
/// Windows path, case and Unicode form ignored.
pub fn path_parts(path: &str) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization;
    let drive = path.as_bytes().get(1) == Some(&b':');
    let windows = drive || path.starts_with("\\\\");
    path.split(|c| c == '/' || (windows && c == '\\'))
        .filter(|p| !p.is_empty())
        .map(|p| p.nfc().collect::<String>().to_lowercase())
        .collect()
}

async fn load_tags(
    conn: &mut SqliteConnection,
    s: &Schema,
    lib: &mut PlexLibrary,
    collections: Vec<CollectionRow>,
) -> Result<(), ReadError> {
    const COLLECTION_TAG: i64 = 2;
    const GUID_TAG: i64 = 314;
    let mut members: HashMap<i64, Vec<(i64, Option<i64>, i64)>> = HashMap::new();
    let mut tags: HashMap<i64, (Option<i64>, String)> = HashMap::new();
    if s.has("tags", "tag_type") && s.has("taggings", "tag_id") {
        let sql = format!(
            "SELECT CAST(t.id AS INTEGER), {}, {}, {} FROM tags t NOT INDEXED \
             WHERE t.tag_type IN ({COLLECTION_TAG}, {GUID_TAG})",
            s.int("tags", "t", "tag_type"),
            s.int("tags", "t", "metadata_item_id"),
            s.text("tags", "t", "tag"),
        );
        let rows: Vec<(i64, i64, Option<i64>, Text)> = sqlx::query_as(AssertSqlSafe(sql))
            .fetch_all(&mut *conn)
            .await?;
        let mut guids: HashMap<i64, Id> = HashMap::new();
        for (id, kind, item, tag) in rows {
            let tag = text(tag).unwrap_or_default();
            if kind == COLLECTION_TAG {
                tags.insert(id, (item, tag));
            } else if let Some(guid) = parse_guid(&tag) {
                guids.insert(id, guid.id);
            }
        }
        let sql = format!(
            "SELECT CAST(g.id AS INTEGER), CAST(g.tag_id AS INTEGER), \
             CAST(g.metadata_item_id AS INTEGER), {} \
             FROM taggings g NOT INDEXED JOIN tags t ON t.id = g.tag_id \
             WHERE t.tag_type IN ({COLLECTION_TAG}, {GUID_TAG}) \
             AND g.metadata_item_id IS NOT NULL",
            s.int("taggings", "g", "index"),
        );
        let rows: Vec<(i64, i64, i64, Option<i64>)> = sqlx::query_as(AssertSqlSafe(sql))
            .fetch_all(&mut *conn)
            .await?;
        for (id, tag, item, order) in rows {
            if let Some(guid) = guids.get(&tag) {
                if let Some(item) = lib.items.get_mut(&item)
                    && (item.kind == MOVIE || item.kind == SHOW)
                {
                    item.ids.insert(guid.clone());
                }
            } else {
                members.entry(tag).or_default().push((item, order, id));
            }
        }
    }

    let mut at: HashMap<String, usize> = HashMap::new();
    for (id, section, tag_id, name, mode) in collections {
        let mut rows: Vec<(i64, Option<i64>, i64)> = tags
            .iter()
            .filter(|(tag, (item, title))| {
                Some(**tag) == tag_id || *item == Some(id) || *title == name
            })
            .filter_map(|(tag, _)| members.get(tag))
            .flatten()
            .filter(|(item, _, _)| {
                lib.items
                    .get(item)
                    .is_some_and(|i| section.is_none() || i.section == section)
            })
            .copied()
            .collect();
        rows.sort_by_cached_key(|(item, order, tagging)| {
            let item = &lib.items[item];
            let (number, word) = match mode {
                SortMode::Custom => (order.unwrap_or(i64::MAX), String::new()),
                SortMode::Release => (item.released.unwrap_or(i64::MAX), String::new()),
                SortMode::Alphabetical => (
                    0,
                    item.title_sort
                        .as_ref()
                        .unwrap_or(&item.title)
                        .to_lowercase(),
                ),
            };
            (number, word, *tagging)
        });
        // Two collections of one name (a movie and a TV library) are one here.
        let slot = *at.entry(name.to_lowercase()).or_insert_with(|| {
            lib.collections.push(Collection {
                name,
                items: Vec::new(),
            });
            lib.collections.len() - 1
        });
        let into = &mut lib.collections[slot].items;
        let mut have: HashSet<i64> = into.iter().copied().collect();
        into.extend(rows.iter().map(|r| r.0).filter(|item| have.insert(*item)));
    }
    Ok(())
}

async fn load_settings(
    conn: &mut SqliteConnection,
    s: &Schema,
    lib: &mut PlexLibrary,
) -> Result<(), ReadError> {
    const T: &str = "metadata_item_settings";
    let sql = format!(
        "SELECT CAST(w.account_id AS INTEGER), {}, {views}, {offset}, {} \
         FROM metadata_item_settings w NOT INDEXED \
         WHERE w.account_id IS NOT NULL AND ({views} > 0 OR {offset} > 0)",
        s.text(T, "w", "guid"),
        s.text(T, "w", "last_viewed_at"),
        views = s.int(T, "w", "view_count"),
        offset = s.int(T, "w", "view_offset"),
    );
    type SettingRow = (i64, Text, Option<i64>, Option<i64>, Text);
    let rows: Vec<SettingRow> = sqlx::query_as(AssertSqlSafe(sql))
        .fetch_all(&mut *conn)
        .await?;
    let known: HashSet<&str> = lib.items.values().map(|i| i.guid.as_str()).collect();
    let mut wanted: HashSet<(i64, String)> = HashSet::new();
    let mut settings = Vec::with_capacity(rows.len());
    for (account, guid, views, offset, at) in rows {
        let Some(guid) = text(guid).filter(|g| !lib.other_guids.contains(g)) else {
            continue;
        };
        let at = when(at);
        if at.is_none() || !known.contains(guid.as_str()) {
            wanted.insert((account, guid.clone()));
        }
        settings.push(Setting {
            account,
            guid,
            views: views.unwrap_or(0).max(0),
            offset_ms: offset.unwrap_or(0).max(0),
            at,
        });
    }

    if !wanted.is_empty() && s.has("metadata_item_views", "guid") {
        const V: &str = "metadata_item_views";
        #[derive(sqlx::FromRow)]
        struct Row {
            account: Option<i64>,
            guid: Text,
            kind: Option<i64>,
            at: Text,
            title: Text,
            show_title: Text,
            show_guid: Text,
            season: Option<i64>,
            episode: Option<i64>,
            released: Text,
        }
        let sql = format!(
            "SELECT {} AS account, {} AS guid, {} AS kind, {} AS at, {} AS title, \
             {} AS show_title, {} AS show_guid, {} AS season, {} AS episode, {} AS released \
             FROM metadata_item_views v NOT INDEXED",
            s.int(V, "v", "account_id"),
            s.text(V, "v", "guid"),
            s.int(V, "v", "metadata_type"),
            s.text(V, "v", "viewed_at"),
            s.text(V, "v", "title"),
            s.text(V, "v", "grandparent_title"),
            s.text(V, "v", "grandparent_guid"),
            s.int(V, "v", "parent_index"),
            s.int(V, "v", "index"),
            s.text(V, "v", "originally_available_at"),
        );
        let rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(sql))
            .fetch_all(&mut *conn)
            .await?;
        for r in rows {
            let (Some(account), Some(guid)) = (r.account, text(r.guid)) else {
                continue;
            };
            let key = (account, guid);
            if !wanted.contains(&key) {
                continue;
            }
            let at = when(r.at);
            if lib.views.get(&key).is_some_and(|v| v.at >= at) {
                continue;
            }
            lib.views.insert(
                key,
                View {
                    kind: r.kind.unwrap_or(0),
                    at,
                    title: text(r.title),
                    show_title: text(r.show_title),
                    show_guid: text(r.show_guid),
                    season: r.season,
                    episode: r.episode,
                    released: when(r.released),
                },
            );
        }
        for w in &mut settings {
            if w.at.is_none() {
                w.at = lib
                    .views
                    .get(&(w.account, w.guid.clone()))
                    .and_then(|v| v.at);
            }
        }
    }
    lib.settings = settings;
    Ok(())
}
