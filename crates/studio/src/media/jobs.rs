//! The packaging queue: a `jobs` table, a bounded number of workers.

use crate::db::ClaimedJob;
use crate::media::package::{self, PackageError};
use crate::media::store::{HlsPath, MediaKey};
use crate::state::AppState;
use tokio::io::AsyncWriteExt;

async fn run(state: &AppState, job: &ClaimedJob) -> Result<(), PackageError> {
    let fail = |what: &'static str| {
        move |e: std::io::Error| {
            tracing::error!(error = %e, step = what, "packaging job io error");
            PackageError::Failed
        }
    };
    let tdb = state.db.tenant(&job.tenant);
    let src_key = MediaKey::source(&job.tenant, &job.video_id).ok_or(PackageError::Failed)?;
    let work = state.work_dir.join(&job.job_id);
    tokio::fs::create_dir_all(&work)
        .await
        .map_err(fail("workdir"))?;

    // A local store hands ffmpeg the file in place; an object store is
    // downloaded into the work directory first.
    let input = match state.store.local_path(&src_key) {
        Some(p) if p.exists() => p,
        _ => {
            let Some(mut obj) = state
                .store
                .open(&src_key, None)
                .await
                .map_err(fail("open source"))?
            else {
                return Err(PackageError::Unsupported);
            };
            let local = work.join("source");
            let mut f = tokio::fs::File::create(&local)
                .await
                .map_err(fail("create"))?;
            tokio::io::copy(&mut obj.reader, &mut f)
                .await
                .map_err(fail("download"))?;
            f.flush().await.map_err(fail("flush"))?;
            local
        }
    };

    tdb.set_media_status(&job.video_id, "processing")
        .await
        .map_err(|_| PackageError::Failed)?;
    let out = package::package(
        &state.cfg.ffmpeg_bin,
        &state.cfg.ffprobe_bin,
        &state.cfg.x264_preset,
        &input,
        &work,
    )
    .await?;

    let hls_prefix =
        MediaKey::hls_prefix(&job.tenant, &job.video_id).ok_or(PackageError::Failed)?;
    state
        .store
        .delete_prefix(&hls_prefix)
        .await
        .map_err(fail("clear old"))?;
    for rel in &out.files {
        // Only names on the allow-list are ever stored or served.
        let Some(path) = HlsPath::parse(rel) else {
            tracing::warn!(file = %rel, "packager wrote an unexpected file; skipped");
            continue;
        };
        let key = MediaKey::hls(&job.tenant, &job.video_id, &path).ok_or(PackageError::Failed)?;
        state
            .store
            .put_file(&key, &work.join("hls").join(rel))
            .await
            .map_err(fail("store segment"))?;
    }
    let video = tdb
        .video(&job.video_id)
        .await
        .map_err(|_| PackageError::Failed)?;
    let keep_custom_thumb = video.as_ref().is_some_and(|v| v.has_thumb);
    let mut has_thumb = false;
    if let (Some(thumb), false) = (&out.thumb, keep_custom_thumb) {
        let key = MediaKey::thumb(&job.tenant, &job.video_id).ok_or(PackageError::Failed)?;
        has_thumb = state.store.put_file(&key, thumb).await.is_ok();
    }
    let prefix = MediaKey::video_prefix(&job.tenant, &job.video_id).ok_or(PackageError::Failed)?;
    let bytes = state
        .store
        .size_prefix(&prefix)
        .await
        .map_err(fail("size"))?;
    let renditions = out
        .renditions
        .iter()
        .map(|r| format!("{}p", r.height))
        .collect::<Vec<_>>()
        .join(",");
    tdb.mark_packaged(
        &job.video_id,
        out.duration_secs,
        bytes as i64,
        &renditions,
        has_thumb,
    )
    .await
    .map_err(|_| PackageError::Failed)?;
    Ok(())
}

/// Store a finished local file as a video's source and queue its one-time
/// conversion. Used by the upload route and the demo seeder. The key is built
/// from the tenant and video id; the caller has already checked the video is
/// this tenant's.
pub async fn ingest_source(
    state: &AppState,
    tenant: &crate::ids::TenantId,
    video_id: &str,
    local_file: &std::path::Path,
) -> Result<String, crate::error::ApiError> {
    use crate::error::ApiError;
    let tdb = state.db.tenant(tenant);
    let key = MediaKey::source(tenant, video_id).ok_or(ApiError::NotFound)?;
    state.store.put_file(&key, local_file).await?;
    if let Some(prefix) = MediaKey::video_prefix(tenant, video_id) {
        let size = state.store.size_prefix(&prefix).await?;
        tdb.add_storage_bytes(video_id, size as i64).await?;
    }
    let job = tdb.enqueue_package(video_id).await?;
    state.job_wake.notify_waiters();
    Ok(job)
}

/// Run one claimed job to completion and record the outcome.
pub async fn run_job(state: &AppState, job: ClaimedJob) {
    let started = std::time::Instant::now();
    let result = run(state, &job).await;
    let _ = tokio::fs::remove_dir_all(state.work_dir.join(&job.job_id)).await;
    let tdb = state.db.tenant(&job.tenant);
    match &result {
        Ok(()) => {
            let _ = tdb.finish_job(&job.job_id, None).await;
        }
        Err(e) => {
            let _ = tdb.set_media_status(&job.video_id, "failed").await;
            let _ = tdb.finish_job(&job.job_id, Some(e.public_message())).await;
        }
    }
    tracing::info!(
        tenant = %job.tenant,
        video = %job.video_id,
        job = %job.job_id,
        ok = result.is_ok(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "packaging job finished"
    );
}

/// Process queued jobs on the calling task until the queue is empty
/// (used by the demo seeder and the tests).
pub async fn drain(state: &AppState) {
    while let Ok(Some(job)) = state.db.platform().claim_next_job().await {
        run_job(state, job).await;
    }
}

/// Start `package_concurrency` workers. Each takes one job at a time, so at
/// most that many ffmpeg conversions run at once, whatever the upload rate.
pub fn spawn_workers(state: &AppState) {
    for worker in 0..state.cfg.package_concurrency.max(1) {
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                match state.db.platform().claim_next_job().await {
                    Ok(Some(job)) => run_job(&state, job).await,
                    Ok(None) => {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            state.job_wake.notified(),
                        )
                        .await;
                    }
                    Err(e) => {
                        tracing::error!(error = %e, worker, "job claim failed");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    }
                }
            }
        });
    }
}
