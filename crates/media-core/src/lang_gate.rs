//! Spoken-language gate: flags a library file whose default audio track does
//! not speak the language its tag claims.
//!
//! Why here: Sonarr's import guard reads the language tags, and a release tagged
//! `eng` passes it whatever the audio says (a Hebrew dub tagged eng did, 67
//! times). The first place the audio itself can be checked is after the scanner
//! has indexed the file. So this pass asks the transcoder to listen to three
//! windows of each episode and movie file (`POST /api/transcode/langid`: 25 %,
//! 50 % and 75 % of the runtime, whisper.cpp language detection) and judges the
//! answer against the track's tag, or against English when the track is
//! untagged; and when the title's TMDB original language is English, against
//! English too, so a dub whose tag tells the truth (heb on an English cartoon)
//! is caught as well. A mismatch is FLAGGED (a WARN log line, a row in
//! `media_language_checks`, the admin read endpoint); media-core moves
//! nothing, because the library mount is read-only here. On the NAS,
//! `scripts/reject-foreign-dubs.sh` acts on the one class of flag that has
//! proved certain (untagged, three foreign windows, English title, no English
//! track); a person decides the rest.
//!
//! The judgement, measured on 10 Hebrew-dub files tagged eng and 10 English
//! files with the base model: the label whisper gives a Hebrew window is
//! unstable (he in most, also ar, fr, de, nl), while an English window stays en
//! even at p 0.45. So the rule counts windows that are NOT the expected
//! language: two of three flag the file (10 of 10 Hebrew, 0 of 10 English), two
//! of three matching passes it, anything else is inconclusive. No probability
//! floor: Hebrew windows ran p 0.29 to 0.99.
//!
//! What it does not flag: a foreign-original title (anime) whose file carries
//! the original-language track tagged as such. The tag and the audio agree,
//! and whether the household wants the English dub of that title lives in
//! Sonarr's english-only tag, which media-core cannot see; the check is stored
//! as `ok` and listed with `?verdict=ok`.
//!
//! Cost: media-core decodes nothing. Each file costs the transcoder three 30 s
//! decodes and three detections at nice 19, one file at a time. The pass takes
//! new files first (highest id), then works back through the backlog in batches
//! of [`BATCH`], so an import is checked within one batch of the scan that
//! indexed it even while the backlog runs. A file is checked again only when
//! its size or mtime changes or [`LANGUAGE_RULE`] is bumped.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::db::Db;
use crate::tmdb::{TmdbClient, TmdbFetch};

/// Version of the judgement recipe. Bumping it re-checks every file once.
pub const LANGUAGE_RULE: i64 = 1;
/// Windows that must agree for a verdict.
pub const AGREE: usize = 2;
/// Wait after boot before the first pass (after the duplicate gate's).
pub const BOOT_DELAY: Duration = Duration::from_secs(240);
/// Pause between two files.
pub const PACE: Duration = Duration::from_secs(2);
/// How often a paused pass re-checks whether the scan has finished.
pub const SCAN_POLL: Duration = Duration::from_secs(5);
/// Wait between two passes, and after the transcoder could not answer.
pub const IDLE: Duration = Duration::from_secs(15 * 60);
/// Candidates fetched at a time, newest first.
pub const BATCH: usize = 25;
/// Files between two progress lines of a pass.
pub const PROGRESS_EVERY: u64 = 100;
/// Cap for one transcoder answer (three decodes and detections at nice 19).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The transcoder's answer for one file. The transcoder serializes this type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LangIdReport {
    pub duration_ms: u64,
    /// Audio-relative index (`0:a:N`) of the track that was sampled.
    pub audio_stream: Option<usize>,
    /// That track's language tag as written in the file, if any.
    pub language_tag: Option<String>,
    pub windows: Vec<WindowResult>,
    /// Why the file as a whole could not be sampled.
    pub error: Option<String>,
}

impl LangIdReport {
    /// A report for a file that could not be sampled at all.
    pub fn failed(error: impl Into<String>) -> Self {
        LangIdReport {
            duration_ms: 0,
            audio_stream: None,
            language_tag: None,
            windows: Vec::new(),
            error: Some(error.into()),
        }
    }
}

/// One sampled window: whisper's language code and probability, or why not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowResult {
    pub start_ms: u64,
    pub len_ms: u64,
    pub language: Option<String>,
    pub probability: Option<f32>,
    pub error: Option<String>,
}

/// Whisper's languages as `(whisper code, ISO 639-2/T, ISO 639-2/B)`; the B
/// form repeats the T form where they are the same.
const LANGUAGES: &[(&str, &str, &str)] = &[
    ("af", "afr", "afr"),
    ("am", "amh", "amh"),
    ("ar", "ara", "ara"),
    ("as", "asm", "asm"),
    ("az", "aze", "aze"),
    ("ba", "bak", "bak"),
    ("be", "bel", "bel"),
    ("bg", "bul", "bul"),
    ("bn", "ben", "ben"),
    ("bo", "bod", "tib"),
    ("br", "bre", "bre"),
    ("bs", "bos", "bos"),
    ("ca", "cat", "cat"),
    ("cs", "ces", "cze"),
    ("cy", "cym", "wel"),
    ("da", "dan", "dan"),
    ("de", "deu", "ger"),
    ("el", "ell", "gre"),
    ("en", "eng", "eng"),
    ("es", "spa", "spa"),
    ("et", "est", "est"),
    ("eu", "eus", "baq"),
    ("fa", "fas", "per"),
    ("fi", "fin", "fin"),
    ("fo", "fao", "fao"),
    ("fr", "fra", "fre"),
    ("gl", "glg", "glg"),
    ("gu", "guj", "guj"),
    ("ha", "hau", "hau"),
    ("haw", "haw", "haw"),
    ("he", "heb", "heb"),
    ("hi", "hin", "hin"),
    ("hr", "hrv", "hrv"),
    ("ht", "hat", "hat"),
    ("hu", "hun", "hun"),
    ("hy", "hye", "arm"),
    ("id", "ind", "ind"),
    ("is", "isl", "ice"),
    ("it", "ita", "ita"),
    ("ja", "jpn", "jpn"),
    ("jw", "jav", "jav"),
    ("ka", "kat", "geo"),
    ("kk", "kaz", "kaz"),
    ("km", "khm", "khm"),
    ("kn", "kan", "kan"),
    ("ko", "kor", "kor"),
    ("la", "lat", "lat"),
    ("lb", "ltz", "ltz"),
    ("ln", "lin", "lin"),
    ("lo", "lao", "lao"),
    ("lt", "lit", "lit"),
    ("lv", "lav", "lav"),
    ("mg", "mlg", "mlg"),
    ("mi", "mri", "mao"),
    ("mk", "mkd", "mac"),
    ("ml", "mal", "mal"),
    ("mn", "mon", "mon"),
    ("mr", "mar", "mar"),
    ("ms", "msa", "may"),
    ("mt", "mlt", "mlt"),
    ("my", "mya", "bur"),
    ("ne", "nep", "nep"),
    ("nl", "nld", "dut"),
    ("nn", "nno", "nno"),
    ("no", "nor", "nob"),
    ("oc", "oci", "oci"),
    ("pa", "pan", "pan"),
    ("pl", "pol", "pol"),
    ("ps", "pus", "pus"),
    ("pt", "por", "por"),
    ("ro", "ron", "rum"),
    ("ru", "rus", "rus"),
    ("sa", "san", "san"),
    ("sd", "snd", "snd"),
    ("si", "sin", "sin"),
    ("sk", "slk", "slo"),
    ("sl", "slv", "slv"),
    ("sn", "sna", "sna"),
    ("so", "som", "som"),
    ("sq", "sqi", "alb"),
    ("sr", "srp", "srp"),
    ("su", "sun", "sun"),
    ("sv", "swe", "swe"),
    ("sw", "swa", "swa"),
    ("ta", "tam", "tam"),
    ("te", "tel", "tel"),
    ("tg", "tgk", "tgk"),
    ("th", "tha", "tha"),
    ("tk", "tuk", "tuk"),
    ("tl", "tgl", "fil"),
    ("tr", "tur", "tur"),
    ("tt", "tat", "tat"),
    ("uk", "ukr", "ukr"),
    ("ur", "urd", "urd"),
    ("uz", "uzb", "uzb"),
    ("vi", "vie", "vie"),
    ("yi", "yid", "yid"),
    ("yo", "yor", "yor"),
    ("yue", "yue", "yue"),
    ("zh", "zho", "chi"),
];

/// Languages whisper cannot tell apart reliably; a window heard as one member
/// matches a tag for any other.
const SAME: &[&[&str]] = &[&["no", "nn"], &["zh", "yue"], &["sr", "hr", "bs"]];

/// Whisper's code for a language tag in any of the forms files carry (ISO
/// 639-1, 639-2/T, 639-2/B, a few legacy aliases). `None` for an
/// undetermined tag (`und`, `unk`, `mis`, `zxx`, `mul`) or an unknown one.
pub fn whisper_code(tag: &str) -> Option<&'static str> {
    let tag = tag.trim().to_ascii_lowercase();
    let tag = match tag.as_str() {
        "iw" => "he",
        "nb" => "no",
        "jv" => "jw",
        "cmn" => "zh",
        other => other,
    };
    LANGUAGES
        .iter()
        .find(|(code, t, b)| *code == tag || *t == tag || *b == tag)
        .map(|(code, _, _)| *code)
}

/// Whether whisper's `heard` code counts as the `expected` one.
pub fn same_language(heard: &str, expected: &str) -> bool {
    heard == expected
        || SAME
            .iter()
            .any(|group| group.contains(&heard) && group.contains(&expected))
}

/// What a file's audio was judged to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// At least [`AGREE`] windows speak the expected language.
    Ok,
    /// At least [`AGREE`] windows of a tagged track speak something else.
    Mismatch,
    /// At least [`AGREE`] windows of an untagged track are not English.
    UntaggedForeign,
    /// The track's tag and audio agree on a language other than English, but
    /// the title's TMDB original language is English (a dub, honestly tagged).
    NotEnglish,
    /// Enough windows were heard, but neither side reached [`AGREE`].
    Inconclusive,
    /// The file or too many of its windows could not be sampled.
    Error,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Ok => "ok",
            Verdict::Mismatch => "mismatch",
            Verdict::UntaggedForeign => "untagged_foreign",
            Verdict::NotEnglish => "not_english",
            Verdict::Inconclusive => "inconclusive",
            Verdict::Error => "error",
        }
    }

    /// Verdicts a person should look at.
    pub fn is_flag(self) -> bool {
        matches!(
            self,
            Verdict::Mismatch | Verdict::UntaggedForeign | Verdict::NotEnglish
        )
    }
}

/// The verdict for one report and what it was measured against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgement {
    pub verdict: Verdict,
    /// Whisper code the audio should speak: the tag's, or `en` when untagged.
    pub expected: &'static str,
    /// A language at least [`AGREE`] windows were heard as, if any.
    pub majority: Option<String>,
}

/// Judge one transcoder report (see the module doc for the rule).
/// `original_language` is the title's TMDB original language (ISO 639-1),
/// when known; only `en` changes anything (the [`Verdict::NotEnglish`] case).
/// Anime and other foreign-original titles stay informational.
pub fn judge(report: &LangIdReport, original_language: Option<&str>) -> Judgement {
    let tagged = report.language_tag.as_deref().and_then(whisper_code);
    let expected = tagged.unwrap_or("en");
    let heard: Vec<&str> = report
        .windows
        .iter()
        .filter_map(|w| w.language.as_deref())
        .collect();
    let majority = heard
        .iter()
        .find(|l| heard.iter().filter(|o| o == l).count() >= AGREE)
        .map(|l| l.to_string());
    let verdict = if report.error.is_some() || heard.len() < AGREE {
        Verdict::Error
    } else {
        let off = heard.iter().filter(|l| !same_language(l, expected)).count();
        if off >= AGREE {
            if tagged.is_some() {
                Verdict::Mismatch
            } else {
                Verdict::UntaggedForeign
            }
        } else if original_language.and_then(whisper_code) == Some("en")
            && heard.iter().filter(|l| !same_language(l, "en")).count() >= AGREE
        {
            Verdict::NotEnglish
        } else if heard.len() - off >= AGREE {
            Verdict::Ok
        } else {
            Verdict::Inconclusive
        }
    };
    Judgement {
        verdict,
        expected,
        majority,
    }
}

/// A fresh service principal for a background caller: no user is behind the
/// request, so it carries its own sub and a non-admin role.
pub(crate) fn service_bearer(secret: &str, server_id: &str, sub: &str) -> String {
    use emerald_contracts::internal_principal::{
        DEFAULT_TTL_SECS, InternalClaims, encrypt_with_secret,
    };
    let now = chrono::Utc::now().timestamp();
    let claims = InternalClaims {
        iss: "eex".into(),
        sub: sub.into(),
        role: "service".into(),
        auth_mode: "service".into(),
        server_id: server_id.into(),
        device_id: None,
        req_id: format!("mc-{now}"),
        iat: now,
        exp: now + DEFAULT_TTL_SECS,
    };
    encrypt_with_secret(secret.as_bytes(), &claims)
}

/// How the gate reaches the transcoder's `/api/transcode/langid`.
#[derive(Clone)]
pub struct Transcoder {
    url: String,
    secret: Option<String>,
    server_id: String,
    http: emerald_fetch::InternalFetcher,
}

/// Why the transcoder gave no report; the pass stops and retries later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable(pub String);

impl Transcoder {
    /// `None` when no `MEDIA_TRANSCODER_URL` is configured.
    pub fn from_config(config: &Config) -> Option<Self> {
        let url = config.transcoder_url.as_deref()?.trim_end_matches('/');
        Some(Transcoder {
            url: format!("{url}/api/transcode/langid"),
            secret: config.internal_principal_secret.clone(),
            server_id: config.server_id.clone(),
            http: emerald_fetch::InternalFetcher::builder()
                .origin(url)
                .timeout(REQUEST_TIMEOUT)
                // Never take the principal to wherever a redirect points.
                .no_redirects()
                .build()
                .expect("HTTP client (TLS init)"),
        })
    }

    /// Ask for one file. A 403 or 422 is about the file and comes back as a
    /// failed report; anything else that is not a report is `Unavailable`.
    pub async fn identify(&self, path: &str) -> Result<LangIdReport, Unavailable> {
        let mut request = self
            .http
            .post(&self.url)
            .json(&serde_json::json!({ "path": path }));
        if let Some(secret) = &self.secret {
            request = request.bearer_auth(service_bearer(
                secret,
                &self.server_id,
                "service:media-core-language-gate",
            ));
        }
        let response = request
            .send()
            .await
            .map_err(|e| Unavailable(format!("request failed: {e}")))?;
        let status = response.status();
        if status == emerald_fetch::StatusCode::FORBIDDEN
            || status == emerald_fetch::StatusCode::UNPROCESSABLE_ENTITY
        {
            return Ok(LangIdReport::failed(format!(
                "transcoder_{}",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let reason: String = body.chars().take(120).collect();
            return Err(Unavailable(format!("status {}: {reason}", status.as_u16())));
        }
        response
            .json::<LangIdReport>()
            .await
            .map_err(|e| Unavailable(format!("unreadable report: {e}")))
    }
}

/// Knobs for [`run_pass`]; tests shrink the waits to zero.
#[derive(Debug, Clone, Copy)]
pub struct Pacing {
    pub pace: Duration,
    pub scan_poll: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Pacing {
            pace: PACE,
            scan_poll: SCAN_POLL,
        }
    }
}

/// What one pass did. Each candidate ends up in one of `checked` / `skipped`;
/// `flagged` and `errors` count verdicts among the checked.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct PassReport {
    pub pending: u64,
    pub checked: u64,
    pub skipped: u64,
    pub flagged: u64,
    pub errors: u64,
    /// Why the pass ended early (the transcoder could not answer).
    pub stopped: Option<String>,
}

/// `(file_id, path, size_bytes, mtime)` of a file with no current check.
type Candidate = (i64, String, i64, String);

/// Episode and movie files with no check under this rule, or whose file
/// changed since. Order: replaced files of already-checked rows, then files
/// indexed in the last [`RECENT`] (new imports), then the backlog by how
/// much the household watches the title (watch-state rows on any episode of
/// the show, or on the movie), newest first within each.
const CANDIDATES: &str = "WITH activity AS ( \
       SELECT e.file_id AS file_id, s.n AS n FROM episodes e JOIN ( \
         SELECT e2.show_id AS show_id, COUNT(*) AS n FROM media_watch_state w \
         JOIN episodes e2 ON w.media_kind = 'episode' AND e2.id = w.media_id \
         GROUP BY e2.show_id) s ON s.show_id = e.show_id \
       UNION ALL \
       SELECT m.file_id, COUNT(*) FROM media_watch_state w \
       JOIN movies m ON w.media_kind = 'movie' AND m.id = w.media_id \
       GROUP BY m.file_id), \
     watched AS (SELECT file_id, MAX(n) AS n FROM activity GROUP BY file_id) \
     SELECT mf.id, mf.path, mf.size_bytes, mf.mtime \
     FROM media_files mf LEFT JOIN media_language_checks lc ON lc.file_id = mf.id \
     LEFT JOIN watched wa ON wa.file_id = mf.id \
     WHERE (EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = mf.id) \
            OR EXISTS (SELECT 1 FROM movies m WHERE m.file_id = mf.id)) \
       AND (lc.file_id IS NULL OR lc.rule <> ?1 \
            OR lc.size_bytes <> mf.size_bytes OR lc.mtime <> mf.mtime) \
     ORDER BY CASE WHEN lc.file_id IS NOT NULL AND lc.rule = ?1 THEN 0 \
                   WHEN mf.scanned_at >= ?3 THEN 1 ELSE 2 END, \
              COALESCE(wa.n, 0) DESC, mf.id DESC \
     LIMIT ?2";

/// How far back a file's index time makes it a new import, checked first.
pub const RECENT: chrono::Duration = chrono::Duration::days(7);

async fn candidates(db: &Db, limit: usize) -> Result<Vec<Candidate>, sqlx::Error> {
    let cutoff = (chrono::Utc::now() - RECENT).to_rfc3339();
    sqlx::query_as::<_, Candidate>(CANDIDATES)
        .bind(LANGUAGE_RULE)
        .bind(limit as i64)
        .bind(cutoff)
        .fetch_all(&db.pool)
        .await
}

/// `(kind, row id, tmdb_id, original_language)` of the title a file backs.
type Owner = (&'static str, i64, Option<i64>, Option<String>);

async fn owner(db: &Db, file_id: i64) -> Result<Option<Owner>, sqlx::Error> {
    let show: Option<(i64, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT s.id, s.tmdb_id, s.original_language FROM episodes e \
         JOIN shows s ON s.id = e.show_id WHERE e.file_id = ? LIMIT 1",
    )
    .bind(file_id)
    .fetch_optional(&db.pool)
    .await?;
    if let Some((id, tmdb_id, lang)) = show {
        return Ok(Some(("tv", id, tmdb_id, lang)));
    }
    let movie: Option<(i64, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT id, tmdb_id, original_language FROM movies WHERE file_id = ? LIMIT 1",
    )
    .bind(file_id)
    .fetch_optional(&db.pool)
    .await?;
    Ok(movie.map(|(id, tmdb_id, lang)| ("movie", id, tmdb_id, lang)))
}

/// The TMDB original language of the title `file_id` backs, read from its
/// row, or fetched once from TMDB and stored there (`''` when TMDB has none,
/// so it is not asked again). `None` when unknown: no TMDB match, or TMDB
/// could not answer this time (the check then judges without it).
async fn original_language(db: &Db, tmdb: &TmdbClient, file_id: i64) -> Option<String> {
    let (kind, id, tmdb_id, stored) = owner(db, file_id).await.ok().flatten()?;
    if let Some(lang) = stored {
        return (!lang.is_empty()).then_some(lang);
    }
    let fetched = match tmdb.original_language(kind, tmdb_id?).await {
        TmdbFetch::Found(lang) => lang.unwrap_or_default(),
        TmdbFetch::DefinitiveMiss => String::new(),
        TmdbFetch::Transient => return None,
    };
    let update = if kind == "tv" {
        "UPDATE shows SET original_language = ? WHERE id = ?"
    } else {
        "UPDATE movies SET original_language = ? WHERE id = ?"
    };
    if let Err(e) = sqlx::query(update)
        .bind(&fetched)
        .bind(id)
        .execute(&db.pool)
        .await
    {
        tracing::warn!(error = %e, "language gate: original language write failed");
    }
    (!fetched.is_empty()).then_some(fetched)
}

/// Episode and movie files still waiting for a check under this rule.
pub async fn pending_count(db: &Db) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_files mf \
         LEFT JOIN media_language_checks lc ON lc.file_id = mf.id \
         WHERE (EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = mf.id) \
                OR EXISTS (SELECT 1 FROM movies m WHERE m.file_id = mf.id)) \
           AND (lc.file_id IS NULL OR lc.rule <> ? \
                OR lc.size_bytes <> mf.size_bytes OR lc.mtime <> mf.mtime)",
    )
    .bind(LANGUAGE_RULE)
    .fetch_one(&db.pool)
    .await
}

/// Store one file's report and verdict, replacing any earlier check.
async fn store(
    db: &Db,
    file_id: i64,
    size_bytes: i64,
    mtime: &str,
    report: &LangIdReport,
    original_language: Option<&str>,
    judgement: &Judgement,
) -> Result<(), sqlx::Error> {
    let windows = serde_json::to_string(&report.windows).unwrap_or_else(|_| "[]".into());
    sqlx::query(
        "INSERT INTO media_language_checks \
         (file_id, rule, size_bytes, mtime, audio_stream, language_tag, original_language, \
          expected, majority, verdict, windows_json, error, checked_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(file_id) DO UPDATE SET rule = excluded.rule, \
         size_bytes = excluded.size_bytes, mtime = excluded.mtime, \
         audio_stream = excluded.audio_stream, language_tag = excluded.language_tag, \
         original_language = excluded.original_language, \
         expected = excluded.expected, majority = excluded.majority, \
         verdict = excluded.verdict, windows_json = excluded.windows_json, \
         error = excluded.error, checked_at = excluded.checked_at",
    )
    .bind(file_id)
    .bind(LANGUAGE_RULE)
    .bind(size_bytes)
    .bind(mtime)
    .bind(report.audio_stream.map(|s| s as i64))
    .bind(report.language_tag.as_deref())
    .bind(original_language)
    .bind(judgement.expected)
    .bind(judgement.majority.as_deref())
    .bind(judgement.verdict.as_str())
    .bind(windows)
    .bind(report.error.as_deref())
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&db.pool)
    .await
    .map(|_| ())
}

/// `he 0.81, ar 0.32, -` for a log line.
fn heard_summary(report: &LangIdReport) -> String {
    report
        .windows
        .iter()
        .map(|w| match (&w.language, w.probability) {
            (Some(l), Some(p)) => format!("{l} {p:.2}"),
            (Some(l), None) => l.clone(),
            _ => "-".into(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One pass: check every episode and movie file lacking a current check,
/// newest first, one at a time. Never errors and never touches a file: an
/// unreachable transcoder ends the pass early (`stopped`) with nothing stored
/// for the file it was asked about.
pub async fn run_pass(
    db: &Db,
    transcoder: &Transcoder,
    tmdb: &TmdbClient,
    scanning: &AtomicBool,
    pacing: Pacing,
) -> PassReport {
    let mut report = PassReport::default();
    match pending_count(db).await {
        Ok(0) => return report,
        Ok(n) => report.pending = n as u64,
        Err(e) => {
            tracing::warn!(error = %e, "language gate: pending count failed");
            return report;
        }
    }
    tracing::info!(pending = report.pending, "language gate pass starting");
    let started = std::time::Instant::now();
    // Files skipped this pass (missing or resized: the scanner's to re-index).
    let mut skipped: HashSet<i64> = HashSet::new();
    loop {
        let batch = match candidates(db, BATCH + skipped.len()).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "language gate: candidate query failed");
                break;
            }
        };
        let batch: Vec<Candidate> = batch
            .into_iter()
            .filter(|c| !skipped.contains(&c.0))
            .collect();
        if batch.is_empty() {
            break;
        }
        for (file_id, path, size_bytes, mtime) in batch {
            while scanning.load(Ordering::SeqCst) {
                tokio::time::sleep(pacing.scan_poll).await;
            }
            match tokio::fs::metadata(&path).await {
                Ok(meta) if meta.len() as i64 == size_bytes => {}
                _ => {
                    skipped.insert(file_id);
                    report.skipped += 1;
                    continue;
                }
            }
            let answer = match transcoder.identify(&path).await {
                Ok(answer) => answer,
                Err(Unavailable(reason)) => {
                    tracing::info!(file_id, reason = %reason, "language gate: transcoder did not answer; pass stopped");
                    report.stopped = Some(reason);
                    return report;
                }
            };
            let original = original_language(db, tmdb, file_id).await;
            let judgement = judge(&answer, original.as_deref());
            if let Err(e) = store(
                db,
                file_id,
                size_bytes,
                &mtime,
                &answer,
                original.as_deref(),
                &judgement,
            )
            .await
            {
                tracing::warn!(file_id, error = %e, "language gate: write failed");
            }
            report.checked += 1;
            match judgement.verdict {
                v if v.is_flag() => {
                    report.flagged += 1;
                    tracing::warn!(
                        file_id,
                        path = %path,
                        verdict = v.as_str(),
                        tag = answer.language_tag.as_deref().unwrap_or("none"),
                        original = original.as_deref().unwrap_or("unknown"),
                        expected = judgement.expected,
                        majority = judgement.majority.as_deref().unwrap_or("none"),
                        heard = %heard_summary(&answer),
                        "language gate: spoken language does not match"
                    );
                }
                Verdict::Error => {
                    report.errors += 1;
                    tracing::debug!(file_id, path = %path, error = ?answer.error, heard = %heard_summary(&answer), "language gate: not sampled");
                }
                v => {
                    tracing::debug!(file_id, verdict = v.as_str(), heard = %heard_summary(&answer), "language gate: checked")
                }
            }
            let done = report.checked + report.skipped;
            if done.is_multiple_of(PROGRESS_EVERY) {
                tracing::info!(
                    done,
                    pending = report.pending,
                    flagged = report.flagged,
                    errors = report.errors,
                    elapsed_secs = started.elapsed().as_secs(),
                    "language gate pass progress"
                );
            }
            if !pacing.pace.is_zero() {
                tokio::time::sleep(pacing.pace).await;
            }
        }
    }
    tracing::info!(
        checked = report.checked,
        skipped = report.skipped,
        flagged = report.flagged,
        errors = report.errors,
        elapsed_secs = started.elapsed().as_secs(),
        "language gate pass complete"
    );
    report
}

/// `MEDIA_LANGUAGE_GATE=off` (or 0/false/no) disables the background pass; it
/// is on by default and idle without a transcoder URL.
pub fn enabled_from_env() -> bool {
    !matches!(
        std::env::var("MEDIA_LANGUAGE_GATE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "off" | "0" | "false" | "no"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn report(tag: Option<&str>, heard: &[Option<&str>]) -> LangIdReport {
        LangIdReport {
            duration_ms: 1_440_000,
            audio_stream: Some(0),
            language_tag: tag.map(str::to_string),
            windows: heard
                .iter()
                .enumerate()
                .map(|(i, l)| WindowResult {
                    start_ms: 360_000 * (i as u64 + 1),
                    len_ms: 30_000,
                    language: l.map(str::to_string),
                    probability: l.map(|_| 0.5),
                    error: l.is_none().then(|| "decode_failed".to_string()),
                })
                .collect(),
            error: None,
        }
    }

    #[test]
    fn tags_map_to_whisper_codes_in_every_form() {
        for (tag, code) in [
            ("eng", "en"),
            ("EN", "en"),
            ("heb", "he"),
            ("iw", "he"),
            ("fre", "fr"),
            ("fra", "fr"),
            ("ger", "de"),
            ("chi", "zh"),
            ("nob", "no"),
            ("jpn", "ja"),
        ] {
            assert_eq!(whisper_code(tag), Some(code), "{tag}");
        }
        for tag in ["und", "unk", "mis", "zxx", "mul", "", "qaa"] {
            assert_eq!(whisper_code(tag), None, "{tag}");
        }
    }

    /// The calibration rows: Hebrew dubs tagged eng as whisper base heard them.
    #[test]
    fn hebrew_tagged_eng_is_a_mismatch_however_whisper_labels_it() {
        for heard in [
            [Some("he"), Some("he"), Some("he")],
            [Some("ar"), Some("he"), Some("nl")],
            [Some("hi"), Some("fr"), Some("he")],
            [Some("he"), Some("ms"), Some("he")],
        ] {
            let j = judge(&report(Some("eng"), &heard), None);
            assert_eq!(j.verdict, Verdict::Mismatch, "{heard:?}");
            assert_eq!(j.expected, "en");
        }
        let j = judge(
            &report(Some("eng"), &[Some("ar"), Some("he"), Some("nl")]),
            None,
        );
        assert_eq!(j.majority, None);
        let j = judge(
            &report(Some("eng"), &[Some("he"), Some("ms"), Some("he")]),
            None,
        );
        assert_eq!(j.majority.as_deref(), Some("he"));
    }

    #[test]
    fn english_and_matching_tags_pass() {
        let j = judge(
            &report(Some("eng"), &[Some("en"), Some("en"), Some("en")]),
            None,
        );
        assert_eq!(
            (j.verdict, j.majority.as_deref()),
            (Verdict::Ok, Some("en"))
        );
        let j = judge(
            &report(Some("jpn"), &[Some("ja"), Some("ja"), Some("en")]),
            None,
        );
        assert_eq!(j.verdict, Verdict::Ok);
        let j = judge(
            &report(Some("nor"), &[Some("nn"), Some("no"), Some("nn")]),
            None,
        );
        assert_eq!(j.verdict, Verdict::Ok);
        let j = judge(&report(None, &[Some("en"), Some("de"), Some("en")]), None);
        assert_eq!(j.verdict, Verdict::Ok);
    }

    #[test]
    fn a_dub_honestly_tagged_is_flagged_only_on_an_english_original_title() {
        let dub = report(Some("heb"), &[Some("he"), Some("ar"), Some("he")]);
        let j = judge(&dub, Some("en"));
        assert_eq!(j.verdict, Verdict::NotEnglish);
        assert!(j.verdict.is_flag());
        // Anime and other foreign-original titles stay informational.
        assert_eq!(judge(&dub, Some("he")).verdict, Verdict::Ok);
        assert_eq!(judge(&dub, None).verdict, Verdict::Ok);
        let anime = report(Some("jpn"), &[Some("ja"), Some("ja"), Some("ja")]);
        assert_eq!(judge(&anime, Some("ja")).verdict, Verdict::Ok);
        // A lying tag stays a mismatch; English audio passes.
        let lie = report(Some("eng"), &[Some("he"), Some("he"), Some("en")]);
        assert_eq!(judge(&lie, Some("en")).verdict, Verdict::Mismatch);
        let eng = report(Some("eng"), &[Some("en"), Some("en"), Some("he")]);
        assert_eq!(judge(&eng, Some("en")).verdict, Verdict::Ok);
    }

    #[tokio::test]
    async fn pass_reads_the_stored_original_language_and_orders_by_watching() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let dub = write(tmp.path(), "dub.mkv", 10);
        let other = write(tmp.path(), "other.mkv", 12);
        let dub_id = seed_file(&db, &dub, 10).await;
        let other_id = seed_file(&db, &other, 12).await;
        seed_episode(&db, dub_id, 1).await;
        seed_episode(&db, other_id, 2).await;
        // Old imports, so watching decides the order: the dub's show is watched.
        sqlx::query("UPDATE media_files SET scanned_at = '2020-01-01T00:00:00+00:00'")
            .execute(&db.pool)
            .await
            .unwrap();
        let dub_show: i64 = sqlx::query_scalar("SELECT show_id FROM episodes WHERE file_id = ?")
            .bind(dub_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE shows SET original_language = 'en' WHERE id = ?")
            .bind(dub_show)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at) \
             SELECT 'u', 'episode', id, 't' FROM episodes WHERE file_id = ?",
        )
        .bind(dub_id)
        .execute(&db.pool)
        .await
        .unwrap();
        let mock = Mock::default();
        for p in [&dub, &other] {
            mock.answers.lock().unwrap().insert(
                p.to_string_lossy().into_owned(),
                report(Some("heb"), &[Some("he"), Some("he"), Some("he")]),
            );
        }
        let transcoder = spawn_mock(mock.clone()).await;
        let report = run_pass(
            &db,
            &transcoder,
            &TmdbClient::new(None),
            &AtomicBool::new(false),
            quick(),
        )
        .await;
        assert_eq!((report.checked, report.flagged), (2, 1));
        assert_eq!(
            *mock.asked.lock().unwrap(),
            [dub.to_string_lossy(), other.to_string_lossy()],
            "the watched show first, though its file is older"
        );
        assert_eq!(
            verdicts(&db).await,
            [
                (dub_id, "not_english".to_string()),
                (other_id, "ok".to_string())
            ]
        );
    }

    #[test]
    fn untagged_foreign_audio_is_flagged_against_english() {
        let j = judge(&report(None, &[Some("es"), Some("es"), Some("en")]), None);
        assert_eq!(j.verdict, Verdict::UntaggedForeign);
        let j = judge(&report(Some("und"), &[Some("fr"), Some("de"), None]), None);
        assert_eq!(j.verdict, Verdict::UntaggedForeign);
    }

    #[test]
    fn too_little_heard_is_inconclusive_or_an_error() {
        let j = judge(&report(Some("eng"), &[Some("en"), Some("he"), None]), None);
        assert_eq!(j.verdict, Verdict::Inconclusive);
        let j = judge(&report(Some("eng"), &[Some("he"), None, None]), None);
        assert_eq!(j.verdict, Verdict::Error);
        let j = judge(&LangIdReport::failed("too_short"), None);
        assert_eq!(j.verdict, Verdict::Error);
        assert!(!Verdict::Inconclusive.is_flag() && !Verdict::Error.is_flag());
    }

    // ---- pass against a stand-in transcoder ----

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};

    #[derive(Clone, Default)]
    struct Mock {
        answers: Arc<Mutex<HashMap<String, LangIdReport>>>,
        asked: Arc<Mutex<Vec<String>>>,
        down: Arc<AtomicBool>,
    }

    async fn langid(
        State(mock): State<Mock>,
        Json(body): Json<serde_json::Value>,
    ) -> Result<Json<LangIdReport>, StatusCode> {
        if mock.down.load(Ordering::SeqCst) {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let path = body["path"].as_str().unwrap_or_default().to_string();
        mock.asked.lock().unwrap().push(path.clone());
        mock.answers
            .lock()
            .unwrap()
            .get(&path)
            .cloned()
            .map(Json)
            .ok_or(StatusCode::FORBIDDEN)
    }

    async fn spawn_mock(mock: Mock) -> Transcoder {
        let app = Router::new()
            .route("/api/transcode/langid", post(langid))
            .with_state(mock);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Transcoder {
            url: format!("http://{addr}/api/transcode/langid"),
            secret: None,
            server_id: String::new(),
            http: emerald_fetch::InternalFetcher::builder()
                .origin(&format!("http://{addr}"))
                .build()
                .unwrap(),
        }
    }

    #[tokio::test]
    async fn the_principal_never_goes_to_a_redirect() {
        let (url, caught) = crate::routes::testsupport::redirect_trap().await;
        let mut config = Config::from_env().unwrap();
        config.transcoder_url = Some(url);
        config.internal_principal_secret = Some("p".repeat(40));
        let transcoder = Transcoder::from_config(&config).unwrap();
        let answer = transcoder.identify("/lib/a.mkv").await;
        assert_eq!(*caught.lock().unwrap(), Vec::<String>::new());
        assert_eq!(answer, Err(Unavailable("status 307: ".into())));
    }

    async fn seed_file(db: &Db, path: &std::path::Path, size: i64) -> i64 {
        sqlx::query(
            "INSERT INTO media_files (path, size_bytes, mtime, audio_tracks_json, \
             subtitle_tracks_json, scanned_at) VALUES (?, ?, 'm1', '[]', '[]', 't')",
        )
        .bind(path.to_string_lossy().into_owned())
        .bind(size)
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn seed_episode(db: &Db, file_id: i64, episode: i64) {
        let show = sqlx::query("INSERT INTO shows (title, added_at) VALUES ('Dora', 't')")
            .execute(&db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
        sqlx::query(
            "INSERT INTO episodes (show_id, season, episode, title, file_id) VALUES (?, 1, ?, 't', ?)",
        )
        .bind(show)
        .bind(episode)
        .bind(file_id)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    fn write(dir: &std::path::Path, name: &str, bytes: usize) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, vec![0u8; bytes]).unwrap();
        p
    }

    async fn verdicts(db: &Db) -> Vec<(i64, String)> {
        sqlx::query_as("SELECT file_id, verdict FROM media_language_checks ORDER BY file_id")
            .fetch_all(&db.pool)
            .await
            .unwrap()
    }

    fn quick() -> Pacing {
        Pacing {
            pace: Duration::ZERO,
            scan_poll: Duration::from_millis(1),
        }
    }

    #[tokio::test]
    async fn pass_flags_a_mismatch_stores_every_verdict_and_resumes() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let heb = write(tmp.path(), "heb.mkv", 10);
        let eng = write(tmp.path(), "eng.mkv", 20);
        let gone = tmp.path().join("gone.mkv");
        let heb_id = seed_file(&db, &heb, 10).await;
        let eng_id = seed_file(&db, &eng, 20).await;
        let gone_id = seed_file(&db, &gone, 30).await;
        let orphan = write(tmp.path(), "orphan.mkv", 5);
        seed_file(&db, &orphan, 5).await;
        seed_episode(&db, heb_id, 1).await;
        seed_episode(&db, eng_id, 2).await;
        seed_episode(&db, gone_id, 3).await;

        let mock = Mock::default();
        mock.answers.lock().unwrap().insert(
            heb.to_string_lossy().into_owned(),
            report(Some("eng"), &[Some("ar"), Some("he"), Some("nl")]),
        );
        mock.answers.lock().unwrap().insert(
            eng.to_string_lossy().into_owned(),
            report(Some("eng"), &[Some("en"), Some("en"), Some("en")]),
        );
        let transcoder = spawn_mock(mock.clone()).await;
        let scanning = AtomicBool::new(false);

        let first = run_pass(&db, &transcoder, &TmdbClient::new(None), &scanning, quick()).await;
        assert_eq!(
            (
                first.pending,
                first.checked,
                first.skipped,
                first.flagged,
                first.errors
            ),
            (3, 2, 1, 1, 0)
        );
        assert_eq!(first.stopped, None);
        assert_eq!(
            verdicts(&db).await,
            [(heb_id, "mismatch".to_string()), (eng_id, "ok".to_string())]
        );
        // Newest first; the file that is not an episode or movie is never asked.
        assert_eq!(
            *mock.asked.lock().unwrap(),
            [eng.to_string_lossy(), heb.to_string_lossy()]
        );

        // Resumable: nothing new, only the missing file is a candidate again.
        mock.asked.lock().unwrap().clear();
        let second = run_pass(&db, &transcoder, &TmdbClient::new(None), &scanning, quick()).await;
        assert_eq!((second.checked, second.skipped), (0, 1));
        assert!(mock.asked.lock().unwrap().is_empty());

        // A replaced file (new size) is checked again, ahead of new files.
        std::fs::write(&heb, vec![0u8; 11]).unwrap();
        sqlx::query("UPDATE media_files SET size_bytes = 11 WHERE id = ?")
            .bind(heb_id)
            .execute(&db.pool)
            .await
            .unwrap();
        mock.answers.lock().unwrap().insert(
            heb.to_string_lossy().into_owned(),
            report(Some("eng"), &[Some("en"), Some("en"), Some("he")]),
        );
        let third = run_pass(&db, &transcoder, &TmdbClient::new(None), &scanning, quick()).await;
        assert_eq!((third.checked, third.flagged), (1, 0));
        assert_eq!(verdicts(&db).await[0], (heb_id, "ok".to_string()));
        assert_eq!(pending_count(&db).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn an_unavailable_transcoder_stops_the_pass_and_stores_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let a = write(tmp.path(), "a.mkv", 10);
        let id = seed_file(&db, &a, 10).await;
        seed_episode(&db, id, 1).await;
        let mock = Mock::default();
        mock.down.store(true, Ordering::SeqCst);
        let transcoder = spawn_mock(mock).await;
        let report = run_pass(
            &db,
            &transcoder,
            &TmdbClient::new(None),
            &AtomicBool::new(false),
            quick(),
        )
        .await;
        assert_eq!(report.checked, 0);
        assert!(report.stopped.as_deref().unwrap().starts_with("status 503"));
        assert!(verdicts(&db).await.is_empty());
    }

    #[tokio::test]
    async fn a_refused_path_is_stored_as_an_error_not_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::connect_memory().await.unwrap();
        let a = write(tmp.path(), "a.mkv", 10);
        let id = seed_file(&db, &a, 10).await;
        sqlx::query("INSERT INTO movies (title, added_at, file_id) VALUES ('M', 't', ?)")
            .bind(id)
            .execute(&db.pool)
            .await
            .unwrap();
        let transcoder = spawn_mock(Mock::default()).await;
        let report = run_pass(
            &db,
            &transcoder,
            &TmdbClient::new(None),
            &AtomicBool::new(false),
            quick(),
        )
        .await;
        assert_eq!((report.checked, report.errors), (1, 1));
        assert_eq!(verdicts(&db).await, [(id, "error".to_string())]);
        assert_eq!(pending_count(&db).await.unwrap(), 0);
    }
}
