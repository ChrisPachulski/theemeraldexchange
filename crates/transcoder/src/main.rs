use tracing::Level;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use transcoder::args::HwEncoder;
use transcoder::encoders;
use transcoder::plan::ReencodePolicy;
use transcoder::{AppState, build_router};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `transcoder print-args`: print the ffmpeg argv for a grant-shaped JSON
    // request on stdin and exit; the service is not started (see print_args.rs).
    if std::env::args().nth(1).as_deref() == Some("print-args") {
        return transcoder::print_args::run_stdio();
    }

    // The pre-encode tools are links to this binary in the image, so that it
    // carries one program (scripts/ci-build-binaries.sh hands over just this).
    let called = std::env::args().next().unwrap_or_default();
    match called.rsplit('/').next() {
        Some("preencode-plan") => {
            std::process::exit(transcoder::preencode::plan_cli::main().into())
        }
        Some("preencode-replay") => {
            std::process::exit(transcoder::preencode::replay_cli::main().into())
        }
        _ => {}
    }

    // §15 telemetry: initialize Glitchtip BEFORE the tracing subscriber so the
    // sentry-tracing layer has a live client to forward to. The guard must live
    // for the whole of main (dropping it flushes + disables reporting), so we
    // bind it here. When no DSN is configured this is a complete no-op.
    let _sentry_guard = init_telemetry();

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "transcoder=info,tower_http=info".into());
    tracing_subscriber::registry()
        .with(env_filter)
        .with(tracing_subscriber::fmt::layer())
        // Bridge tracing into Glitchtip: error! events (including the drained
        // ffmpeg stderr in session.rs) become issues; warn!/info! ride along as
        // breadcrumbs. Inert with no DSN.
        .with(sentry_tracing::SpanLayer::new().with_filter(LevelFilter::INFO))
        .with(
            sentry_tracing::BreadcrumbLayer::new().with_filter(filter_fn(|m| {
                matches!(*m.level(), Level::WARN | Level::INFO)
            })),
        )
        .with(sentry_tracing::ErrorLayer::new().with_filter(LevelFilter::ERROR))
        .init();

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
    let preencode = match transcoder::preencode::Config::from_env() {
        Some(cfg) => match transcoder::preencode::Store::open(cfg.dir.clone(), cfg.max_bytes).await
        {
            Ok(store) => {
                state
                    .sessions
                    .set_preencode(transcoder::preencode::Handle::new(store.clone()));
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
        transcoder::preencode::Worker::new(state.sessions.clone(), store, worker_cfg).spawn()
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
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("transcoder listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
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

/// Initialize the Glitchtip/Sentry SDK from the `GLITCHTIP_DSN` env var (§15;
/// the DSN is distributed server->app at boot). When the var is unset or empty
/// this returns `None` and the SDK stays fully inert, so an off/unconfigured
/// deploy is a clean no-op rather than a hard failure (mirrors media-core's
/// off-mode-validates-cleanly posture). The returned guard must be held for the
/// lifetime of `main`. Crash data is per-self-hoster (island); no PII is sent.
fn init_telemetry() -> Option<sentry::ClientInitGuard> {
    let dsn = match std::env::var("GLITCHTIP_DSN") {
        Ok(d) if !d.trim().is_empty() => d,
        _ => return None,
    };
    // sentry 0.49 marks ClientOptions #[non_exhaustive]; a struct literal
    // (even with ..Default::default()) no longer compiles outside the crate.
    let mut options = sentry::ClientOptions::default();
    options.release = Some(env!("CARGO_PKG_VERSION").into());
    options.send_default_pii = false;
    Some(sentry::init((dsn, options)))
}

/// Await the first OS shutdown signal so axum can drain in-flight requests and
/// the session manager's `Drop`/sweeper escalation can SIGTERM→grace→SIGKILL
/// every live ffmpeg child cleanly.
///
/// Docker `stop`/compose `down` deliver **SIGTERM** to PID 1 — not SIGINT — so
/// trapping only `ctrl_c()` (SIGINT) means the graceful path never fires in
/// prod: after the ~10s stop grace Docker sends SIGKILL and hard-aborts every
/// in-flight transcode on each redeploy. We therefore select over BOTH signals.
/// (compose `stop_grace_period` must exceed `KILL_GRACE_MS` so the child-level
/// flush has time to complete.)
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        // If we can't install the SIGTERM handler, degrade to SIGINT-only
        // rather than aborting boot.
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("could not install SIGTERM handler: {e}; SIGINT only");
                ctrl_c.await;
                tracing::info!(signal = "SIGINT", "shutdown signal received");
                return;
            }
        };
        tokio::select! {
            _ = ctrl_c => tracing::info!(signal = "SIGINT", "shutdown signal received"),
            _ = sigterm.recv() => tracing::info!(signal = "SIGTERM", "shutdown signal received"),
        }
    }

    #[cfg(not(unix))]
    {
        ctrl_c.await;
        tracing::info!(signal = "SIGINT", "shutdown signal received");
    }
}
