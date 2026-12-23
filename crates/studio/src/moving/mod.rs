//! Moving a customer over from Vimeo OTT: upload, preview, apply.
//!
//! The mover (`crates/studio-mover`) turns the export into a plan; the
//! database module (`db/moves.rs`) brings the plan into the tenant. This
//! module is what stands between them and the person doing it:
//!
//! * A preview is a rehearsal: the same computation as applying, thrown away
//!   at the end.
//! * It carries a digest of every file, setting and answer, and of the plan
//!   made from them. Applying reads the files again and refuses unless it
//!   arrives at the same digest, and that is the one the owner confirmed.

pub mod files;
pub mod words;

use crate::db::{DbError, Decisions, MoveResult, MoveRow, Pass, Scope, TenantDb};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use files::{BadFile, StoredBundle};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use studio_mover::model::ImportPlan;
use studio_mover::report::{MoveReport, Outcome};
use studio_mover::{Options, run_move};

/// Everything about a preview that is not in the files.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MoveOptions {
    /// Zones of times that carry none, by kind of file. `None`: such times
    /// are held for a person.
    #[serde(default)]
    pub customers_zone: Option<String>,
    #[serde(default)]
    pub transactions_zone: Option<String>,
    /// The last export: from applying it on, renewals are charged here.
    #[serde(default)]
    pub cut_over: bool,
    #[serde(default)]
    pub decisions: Decisions,
}

impl MoveOptions {
    fn for_mover(&self, tenant: &str) -> Result<Options, &'static str> {
        let zone = |z: &Option<String>, field| match z.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(z) => z.parse::<chrono_tz::Tz>().map(Some).map_err(|_| field),
        };
        Ok(Options {
            tenant: tenant.to_string(),
            customers_naive_tz: zone(&self.customers_zone, "customers_zone")?,
            transactions_naive_tz: zone(&self.transactions_zone, "transactions_zone")?,
            // Without it the mover leaves nothing out for being over. What a
            // passed date means is judged when it is applied.
            as_of: None,
        })
    }
}

/// A tenant's uploads. The id comes from the tenant handle, never a request.
fn dir_of(state: &AppState, db: &TenantDb) -> PathBuf {
    state.moves_dir.join(db.tenant_id().as_str())
}

pub async fn start(state: &AppState, db: &TenantDb) -> ApiResult<String> {
    let id = db.move_start().await?;
    // Whatever is there belongs to a move that is over or abandoned.
    clear_files(state, db).await;
    Ok(id)
}

async fn clear_files(state: &AppState, db: &TenantDb) {
    if let Err(e) = tokio::fs::remove_dir_all(dir_of(state, db)).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::error!(tenant = %db.tenant_id(), error = %e, "uploaded export files could not be removed");
    }
}

pub async fn discard(state: &AppState, db: &TenantDb, id: &str) -> ApiResult<()> {
    if !db.move_discard(id).await? {
        return Err(ApiError::NotFound);
    }
    clear_files(state, db).await;
    Ok(())
}

/// Take one uploaded file (already on disk at `upload`) into the move.
pub async fn add_file(
    state: &AppState,
    db: &TenantDb,
    id: &str,
    name: &str,
    upload: PathBuf,
) -> ApiResult<usize> {
    let (dir, name, max) = (
        dir_of(state, db),
        name.to_string(),
        state.cfg.max_export_bytes,
    );
    let (dir2, up2) = (dir.clone(), upload.clone());
    let taken = tokio::task::spawn_blocking(move || files::take(&dir2, &name, &up2, max)).await;
    let _ = tokio::fs::remove_file(&upload).await;
    let new = taken
        .map_err(|_| ApiError::Internal)?
        .map_err(|e| match e {
            BadFile::Refused(why) => ApiError::BadRequest(why),
            BadFile::TooLarge => ApiError::TooLarge,
            BadFile::Io(e) => e.into(),
        })?;
    let drop_blobs = |blobs: Vec<String>| async move {
        for b in blobs {
            let _ = tokio::fs::remove_file(dir.join(b)).await;
        }
    };
    match db
        .move_add_files(id, &new, files::MAX_FILES, max as i64)
        .await
    {
        Ok(old) => {
            drop_blobs(old).await;
            Ok(new.len())
        }
        Err(e) => {
            drop_blobs(new.into_iter().map(|f| f.blob).collect()).await;
            Err(match e {
                DbError::Invalid("export_size") => ApiError::TooLarge,
                e => e.into(),
            })
        }
    }
}

struct Read {
    plan: ImportPlan,
    report: MoveReport,
    digest: String,
}

/// Run the mover over the stored files.
async fn read(state: &AppState, db: &TenantDb, id: &str, opts: &MoveOptions) -> ApiResult<Read> {
    let files = db.move_files(id).await?;
    if files.is_empty() {
        return Err(ApiError::BadRequest("files"));
    }
    let mover = opts
        .for_mover(db.tenant_id().as_str())
        .map_err(ApiError::BadRequest)?;
    let settings = serde_json::to_vec(opts).map_err(|_| ApiError::Internal)?;
    let dir = dir_of(state, db);
    let out = tokio::task::spawn_blocking(move || -> std::io::Result<Read> {
        let bundle = StoredBundle::open(dir, &files)?;
        let (plan, report) = run_move(&bundle, &mover)?;
        let mut h = Sha256::new();
        for f in &files {
            h.update(f.name.as_bytes());
            h.update([0]);
            h.update(f.sha256.as_bytes());
            h.update([0]);
        }
        h.update((settings.len() as u64).to_le_bytes());
        h.update(&settings);
        serde_json::to_writer(HashWrite(&mut h), &plan)?;
        Ok(Read {
            digest: files::hex(&h.finalize()),
            plan,
            report,
        })
    })
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "the mover stopped");
        ApiError::Internal
    })??;
    Ok(out)
}

struct HashWrite<'a>(&'a mut Sha256);
impl std::io::Write for HashWrite<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn open_move(db: &TenantDb, id: &str) -> ApiResult<MoveRow> {
    let row = db.move_row(id).await?.ok_or(ApiError::NotFound)?;
    if row.status == "applied" {
        return Err(ApiError::Conflict);
    }
    Ok(row)
}

/// Rehearse the move. Changes nothing but what the move itself remembers.
pub async fn preview(
    state: &AppState,
    db: &TenantDb,
    id: &str,
    opts: MoveOptions,
) -> ApiResult<Value> {
    open_move(db, id).await?;
    opts.decisions.check().map_err(ApiError::BadRequest)?;
    let _one = state.moving.acquire().await;
    let r = read(state, db, id, &opts).await?;
    let videos: Vec<Value> = if r.plan.purchases.is_empty() {
        Vec::new()
    } else {
        r.plan
            .videos
            .iter()
            .map(|v| json!({"id": v.id, "title": v.title}))
            .collect()
    };
    let summary = summarise(&r.report);
    let report = serde_json::to_string(&r.report).map_err(|_| ApiError::Internal)?;
    let result = db
        .move_settle(Pass {
            plan: Some(r.plan),
            scope: Scope::All,
            fix: None,
            decisions: Some(opts.decisions.clone()),
            cut_over: opts.cut_over,
            mark: None,
            write: false,
        })
        .await?;
    let summary = json!({"export": summary, "would": result, "titles": videos});
    let options = serde_json::to_string(&opts).map_err(|_| ApiError::Internal)?;
    if !db
        .move_previewed(id, &options, &r.digest, &summary.to_string(), &report)
        .await?
    {
        return Err(ApiError::NotFound);
    }
    Ok(json!({"digest": r.digest, "options": opts, "summary": summary}))
}

/// Do what was previewed: the same files, the same answers, or nothing.
pub async fn apply(
    state: &AppState,
    db: &TenantDb,
    id: &str,
    digest: &str,
) -> ApiResult<MoveResult> {
    let row = open_move(db, id).await?;
    if row.status != "previewed" || row.digest.as_deref() != Some(digest) {
        return Err(ApiError::Conflict);
    }
    let opts: MoveOptions = serde_json::from_str(&row.options).map_err(|_| ApiError::Internal)?;
    let _one = state.moving.acquire().await;
    let r = read(state, db, id, &opts).await?;
    if r.digest != digest {
        return Err(ApiError::Conflict);
    }
    // An interrupted billing command has to be finished first; the write
    // itself refuses to run over one.
    state.billing.recover(db).await?;
    let result = db
        .move_settle(Pass {
            plan: Some(r.plan),
            scope: Scope::All,
            fix: None,
            decisions: Some(opts.decisions),
            cut_over: opts.cut_over,
            mark: Some((id, digest)),
            write: true,
        })
        .await?;
    // The export holds personal data and has served its purpose.
    db.move_forget_files(id).await?;
    clear_files(state, db).await;
    Ok(result)
}

const SHOWN: usize = 300;

/// The mover's report, for reading: files with their decisions, the counts,
/// and what was left out.
fn summarise(r: &MoveReport) -> Value {
    let files: Vec<Value> = r
        .files
        .iter()
        .map(|f| {
            let zones: Vec<Value> = r
                .entries
                .iter()
                .filter(|e| {
                    e.file.as_deref() == Some(f.name.as_str())
                        && matches!(e.code, "time_zone_missing" | "time_zone_applied")
                })
                .map(|e| json!({"known": e.code == "time_zone_applied", "detail": e.detail}))
                .collect();
            json!({
                "name": f.name, "kind": f.kind, "rows": f.rows,
                "date_order": f.date_order.as_deref().map(words::date_order),
                "zones": zones,
            })
        })
        .collect();
    let mut left_out = 0u64;
    let mut shown = Vec::new();
    for e in &r.entries {
        if e.outcome != Outcome::NotMoved {
            continue;
        }
        left_out += 1;
        if shown.len() < SHOWN {
            shown.push(json!({
                "file": e.file, "line": e.line, "what": e.source_ref, "detail": e.detail,
                "problem": e.problem, "why": e.why,
            }));
        }
    }
    json!({
        "complete": r.complete,
        "files": files,
        "counts": r.reconciliation,
        "repaired": r.by_outcome.get("repaired").copied().unwrap_or(0),
        "left_out": left_out,
        "left_out_shown": shown,
    })
}
