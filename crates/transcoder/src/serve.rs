//! The transcoder's run loop, shared by the `transcoder` binary and the single-program
//! `emerald` binary (which hands each service its listener).

use std::future::Future;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

use crate::args::HwEncoder;
use crate::encoders;
use crate::plan::ReencodePolicy;
use crate::{AppState, build_router};

/// Resolve the encoder, sweep the scratch dir and serve until `shutdown`
/// resolves. `listener`: an already-bound socket; None binds
/// TRANSCODER_HOST:PORT.
pub async fn serve(
    listener: Option<tokio::net::TcpListener>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), BoxError> {
    // Boot-time hardware-encoder detection (§4.4). Honor TRANSCODER_HW_ENCODER
    // only if the configured encoder is actually built into this ffmpeg;
    // otherwise fall back to libx264 and say so. This MUST run BEFORE we build
    // AppState so the session manager launches ffmpeg with the RESOLVED encoder
    // — otherwise a misconfigured HW family (e.g. nvenc on a binary without
    // h264_nvenc) would crash-loop every session into a 503.
    let ffmpeg_bin = std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".into());
    // detect() only proves an encoder is COMPILED INTO ffmpeg (present in
    // `-encoders`); it does not prove the GPU/driver actually works on this host.
    // validate() smoke-tests each detected HW encoder once, so a GPU-less box
    // where ffmpeg still lists h264_nvenc/h264_vaapi cleanly falls back to CPU
    // at boot instead of crash-looping every session on the first device-open
    // (§audit 1-13).
    let available = encoders::detect(&ffmpeg_bin)
        .await
        .validate(&ffmpeg_bin)
        .await;
    let preferred = HwEncoder::from_env();
    let (resolved, fell_back) = available.resolve(preferred);
    if fell_back {
        tracing::warn!(
            ?preferred,
            "configured HW encoder unavailable; falling back to libx264 (CPU)"
        );
    }
    // Verify the fallback actually exists: resolve() demotes to Cpu blindly,
    // but an ffmpeg built without libx264 has NO working software encoder —
    // every video re-encode would crash-loop to the restart cap and 503.
    // Fail loudly at boot (error log → Glitchtip) rather than at first
    // playback. We deliberately do NOT abort: copy-remux sessions (the common
    // local-library case) use no encoder and still work.
    if resolved == HwEncoder::Cpu && available.cpu_fallback_missing() {
        tracing::error!(
            ffmpeg_bin,
            "ffmpeg has NO usable H.264 encoder: libx264 is missing and no HW encoder \
             survived detection — every video re-encode will fail (remux-only service); \
             fix the ffmpeg build/image"
        );
    }
    tracing::info!(?resolved, available = ?available, "transcoder encoder resolved");

    let mut state = AppState::from_env_with_encoder(resolved).map_err(|e| {
        tracing::error!("transcoder config error: {e}");
        e
    })?;

    // Do not hold startup or ordinary playback on driver initialization. A
    // concurrent DV grant joins the same probe under its own shorter cutoff.
    let sessions = state.sessions.clone();
    tokio::spawn(async move {
        if tokio::time::timeout(
            std::time::Duration::from_secs(8),
            sessions.dolby_vision_available(),
        )
        .await
        .is_err()
        {
            tracing::warn!("Dolby Vision capability check timed out; will retry on demand");
        }
    });

    // Full-hardware VAAPI pipeline (GPU decode + tonemap_vaapi/scale_vaapi +
    // h264_vaapi, no CPU<->GPU round-trip). Only meaningful when the resolved
    // encoder is VAAPI; probe the VPP+encode chain at boot so a GPU without
    // working VAAPI post-processing cleanly keeps the proven software-decode path
    // instead of crash-looping. TRANSCODER_VAAPI_HWDECODE=0 forces it off (escape
    // hatch for a flaky driver), mirroring TRANSCODER_FORCE_CPU.
    if resolved == HwEncoder::Vaapi {
        if vaapi_hwdecode_enabled() {
            let full_hw = encoders::vaapi_full_hw_supported(&ffmpeg_bin).await;
            state.sessions.set_vaapi_hw_decode(full_hw);
            tracing::info!(
                vaapi_full_hw = full_hw,
                "VAAPI full-hardware decode/tone-map pipeline"
            );
        } else {
            tracing::info!("VAAPI full-hardware decode disabled via TRANSCODER_VAAPI_HWDECODE");
        }
    }

    // Opt-in HEVC/AV1 re-encode (TRANSCODER_REENCODE_CODECS, default h264 =
    // off). Each requested codec is smoke-tested on the RESOLVED family with
    // the production encoder options; one that fails is dropped (logged once,
    // inside the probe) and its sessions stay H.264. Nothing runs when the
    // flag is unset.
    let requested = ReencodePolicy::requested_from_env();
    if !requested.is_empty() {
        let policy = encoders::probe_reencode_codecs(&ffmpeg_bin, resolved, &requested).await;
        tracing::info!(
            ?requested,
            usable = ?policy.codecs,
            "re-encode codecs beyond H.264 (clients must also advertise fMP4 decode)"
        );
        state.sessions.set_reencode_policy(policy);
    }

    // Pre-encode store (TRANSCODER_PREENCODE_DIR; unset = feature fully off).
    // Opened BEFORE the scratch boot-sweep so a store placed inside the scratch
    // root is recognized and kept. A store that cannot be opened disables the
    // feature for this boot; playback is unaffected.
    let preencode = match crate::preencode::Config::from_env() {
        Some(cfg) => match crate::preencode::Store::open(cfg.dir.clone(), cfg.max_bytes).await {
            Ok(store) => {
                state
                    .sessions
                    .set_preencode(crate::preencode::Handle::new(store.clone()));
                store.spawn_guard();
                Some((store, cfg.worker))
            }
            Err(e) => {
                tracing::error!(dir = %cfg.dir.display(), error = %e, "pre-encode store unavailable; feature disabled");
                None
            }
        },
        None => None,
    };

    // Durable scratch (not RAM tmpfs anymore): clear any session dirs orphaned
    // by a prior crash/restart before serving, so disk stays bounded by ACTIVE
    // sessions and a finished VOD title's segments never linger across restarts.
    state.sessions.sweep_scratch_on_boot().await;

    // Idle-session sweeper (5s cadence; 30s no-heartbeat → reap).
    let _sweeper = state.sessions.spawn_sweeper();

    // Keyframe warmer: pre-builds the per-file keyframe cache so copy-remux
    // movies play as finite VOD (a real scrubber) instead of "live", even on a
    // first play. Gentle (one file at a time, only while idle); disable with
    // TRANSCODER_KEYFRAME_WARM=0 if it ever needs to be parked.
    let _warmer = if std::env::var("TRANSCODER_KEYFRAME_WARM").as_deref() != Ok("0") {
        Some(state.sessions.spawn_keyframe_warmer())
    } else {
        tracing::info!("keyframe warmer disabled via TRANSCODER_KEYFRAME_WARM=0");
        None
    };

    // Overnight pre-encode worker: encodes queued titles into the store inside
    // TRANSCODER_PREENCODE_WINDOW (no window = serve-only, the task exits).
    let _preencode_worker = preencode.map(|(store, worker_cfg)| {
        crate::preencode::Worker::new(state.sessions.clone(), store, worker_cfg).spawn()
    });

    let host = std::env::var("TRANSCODER_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("TRANSCODER_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8090);

    let app = build_router(state);
    let ip: std::net::IpAddr = host
        .parse()
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    let addr = std::net::SocketAddr::new(ip, port);
    let listener = match listener {
        Some(listener) => listener,
        None => tokio::net::TcpListener::bind(addr).await?,
    };
    tracing::info!("transcoder listening on http://{}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

/// Operator escape hatch for the full-hardware VAAPI decode path. Defaults ON;
/// set `TRANSCODER_VAAPI_HWDECODE` to a falsey value (`0`/`false`/`no`/`off`,
/// case-insensitive) to pin the proven software-decode path regardless of the
/// boot capability probe (mirrors `TRANSCODER_FORCE_CPU` for the encoder).
fn vaapi_hwdecode_enabled() -> bool {
    match std::env::var("TRANSCODER_VAAPI_HWDECODE") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}
