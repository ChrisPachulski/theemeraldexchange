//! Boot-time hardware-encoder detection (§4.4 "Detection at boot").
//!
//! At start we run `ffmpeg -hide_banner -encoders` once and parse the output to
//! learn which H.264 hardware encoders the binary was actually built with. The
//! configured [`HwEncoder`](crate::args::HwEncoder) is only honored if the
//! corresponding encoder is present; otherwise we fall back to `libx264` and
//! log a warning. The parsing is pure (operates on the captured stdout string)
//! so it is tested against a fixture, never a live ffmpeg.

use media_core::launch::{self, Tool};

use crate::args::HwEncoder;
use crate::plan::{ReencodePolicy, VideoCodec};

/// A CPU encode of Dolby Vision still needs a Vulkan filter to interpret
/// the RPU. Try one synthetic frame on this FFmpeg installation. A timeout
/// cancels the probe without caching a negative result for the whole boot.
#[derive(Default)]
pub(crate) struct DolbyVisionProbe {
    usable: tokio::sync::OnceCell<bool>,
    lost_device: std::sync::atomic::AtomicBool,
}

impl DolbyVisionProbe {
    pub(crate) async fn available(&self, ffmpeg_bin: &str) -> bool {
        if self.lost_device.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        *self.usable.get_or_init(|| async {
            let args = [
                "-hide_banner", "-loglevel", "error", "-nostdin",
                "-init_hw_device", "vulkan",
                "-f", "lavfi", "-i", "color=c=black:s=64x64:d=0.1",
                "-vf", crate::args::DOLBY_VISION_SOFTWARE_FILTER,
                "-frames:v", "1", "-f", "null", "-",
            ];
            let result = match launch::command(Tool::Ffmpeg, ffmpeg_bin, &args) {
                Ok(mut cmd) => output_retrying_etxtbsy(cmd.kill_on_drop(true)).await,
                Err(e) => Err(e),
            };
            let usable = matches!(result, Ok(out) if out.status.success());
            if !usable {
                tracing::warn!("Dolby Vision conversion unavailable: FFmpeg could not run libplacebo on Vulkan");
            }
            usable
        }).await
    }

    /// The driver can disappear after a successful boot probe.
    pub(crate) fn lost_device(&self) {
        self.lost_device
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The set of H.264 encoders ffmpeg reported.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvailableEncoders {
    pub libx264: bool,
    pub videotoolbox: bool,
    pub nvenc: bool,
    pub vaapi: bool,
    pub qsv: bool,
}

impl AvailableEncoders {
    /// Parse the stdout of `ffmpeg -encoders`. Each encoder line looks like:
    /// ` V....D h264_videotoolbox    VideoToolbox H.264 Encoder`.
    /// We match on the encoder NAME token (second whitespace field), so a name
    /// appearing only inside a human description never produces a false match.
    pub fn parse(encoders_stdout: &str) -> Self {
        let mut out = AvailableEncoders::default();
        for line in encoders_stdout.lines() {
            // The capability flags column is 6 chars wide; the encoder name is
            // the first whitespace token after it. Be lenient: just scan tokens.
            let mut tokens = line.split_whitespace();
            // Skip the flags token (e.g. "V....D"); the next token is the name.
            let _flags = tokens.next();
            let Some(name) = tokens.next() else { continue };
            match name {
                "libx264" => out.libx264 = true,
                "h264_videotoolbox" => out.videotoolbox = true,
                "h264_nvenc" => out.nvenc = true,
                "h264_vaapi" => out.vaapi = true,
                "h264_qsv" => out.qsv = true,
                _ => {}
            }
        }
        out
    }

    /// Is the encoder for this family present?
    pub fn supports(&self, enc: HwEncoder) -> bool {
        match enc {
            HwEncoder::Cpu => self.libx264,
            HwEncoder::VideoToolbox => self.videotoolbox,
            HwEncoder::Nvenc => self.nvenc,
            HwEncoder::Vaapi => self.vaapi,
            HwEncoder::Qsv => self.qsv,
        }
    }

    /// Resolve the encoder to actually use: honor `preferred` when present,
    /// otherwise fall back to CPU. Returns `(resolved, fell_back)`.
    ///
    /// NOTE: the CPU fallback is assumed, not verified, by this method — pair
    /// it with [`cpu_fallback_missing`](Self::cpu_fallback_missing) at boot so
    /// an ffmpeg built WITHOUT libx264 is flagged loudly instead of silently
    /// "resolving" to an encoder that fails on the first re-encode.
    pub fn resolve(&self, preferred: HwEncoder) -> (HwEncoder, bool) {
        if self.supports(preferred) {
            (preferred, false)
        } else {
            (HwEncoder::Cpu, preferred != HwEncoder::Cpu)
        }
    }

    /// True when the ffmpeg build lacks even `libx264` — the encoder every
    /// fallback path assumes exists. [`resolve`](Self::resolve) demotes an
    /// unavailable HW family to `Cpu` unconditionally, so on such a build the
    /// "fallback" is itself broken: every video re-encode session would spawn
    /// ffmpeg with `-c:v libx264`, die instantly, and crash-loop to the
    /// restart cap (copy-remuxes, which use no encoder, still work). Boot
    /// (`main.rs`) checks this right after detection and logs an ERROR so the
    /// misbuilt image is obvious at deploy time, not at first playback.
    pub fn cpu_fallback_missing(&self) -> bool {
        !self.libx264
    }

    /// Smoke-test each *detected* hardware encoder with a tiny null transcode and
    /// clear any that fails to actually run on this host (§audit 1-13).
    ///
    /// Presence in `ffmpeg -encoders` only proves an encoder was compiled in, not
    /// that the GPU/driver is present and functional. Without this, a GPU-less
    /// host where ffmpeg still lists `h264_nvenc`/`h264_vaapi` would have
    /// [`resolve`](Self::resolve) hand back a hardware family that then dies on
    /// the first real transcode (device-open failure) — a per-session crash-loop
    /// surfacing as a 503 to the user. Here we open the device once at boot via a
    /// 64x64 black-frame encode to `-f null`; anything that exits non-zero is
    /// cleared so `resolve` falls back to libx264/CPU. `libx264` is always CPU
    /// and never smoke-tested.
    pub async fn validate(mut self, ffmpeg_bin: &str) -> Self {
        if self.videotoolbox && !smoke_test(ffmpeg_bin, "h264_videotoolbox").await {
            tracing::warn!("h264_videotoolbox detected but failed smoke test; demoting to CPU");
            self.videotoolbox = false;
        }
        if self.nvenc && !smoke_test(ffmpeg_bin, "h264_nvenc").await {
            tracing::warn!("h264_nvenc detected but failed smoke test; demoting to CPU");
            self.nvenc = false;
        }
        if self.vaapi && !smoke_test(ffmpeg_bin, "h264_vaapi").await {
            tracing::warn!("h264_vaapi detected but failed smoke test; demoting to CPU");
            self.vaapi = false;
        }
        if self.qsv && !smoke_test(ffmpeg_bin, "h264_qsv").await {
            tracing::warn!("h264_qsv detected but failed smoke test; demoting to CPU");
            self.qsv = false;
        }
        self
    }
}

/// Run a throwaway encode to confirm `encoder` actually initializes on this
/// host: encode one 64x64 black frame and discard the output via
/// `ffmpeg -hide_banner -f lavfi -i color=c=black:s=64x64:d=0.1 -c:v <enc> -f null -`.
/// Returns `false` if ffmpeg is missing or the encoder fails to open its device.
///
/// The VAAPI and QSV families are special-cased to mirror the REAL session
/// invocation (see [`crate::args::ffmpeg_args`]): a bare `-c:v h264_qsv`/
/// `h264_vaapi` can auto-init a device and succeed even where the production
/// `hwupload` path fails — which would let [`AvailableEncoders::resolve`] hand
/// back a HW family only for every real transcode to die on a device/upload
/// error (a per-session crash-loop → 503). So for those families we open the
/// device and upload the synthetic frames exactly as production does (VAAPI also
/// pins `-low_power 1`), making a passing smoke test genuinely imply a working
/// encode.
/// Run a `Command` to completion, retrying the rare transient ETXTBSY
/// ("text file busy"). See `session::spawn_retrying_etxtbsy` for the fork→exec
/// race this guards (another thread's `fork()` momentarily inherits a
/// just-written executable's write fd). No-op for the installed ffmpeg in
/// production; removes the flake where the detection tests write+exec a fresh
/// stub per case. `Command::output` borrows `&mut self`, so the same builder is
/// retried in place. Errno-specific and bounded.
async fn output_retrying_etxtbsy(
    cmd: &mut tokio::process::Command,
) -> std::io::Result<std::process::Output> {
    let mut attempt = 0u8;
    loop {
        match cmd.output().await {
            Ok(out) => return Ok(out),
            Err(e)
                if attempt < 5
                    && (e.kind() == std::io::ErrorKind::ExecutableFileBusy
                        || e.raw_os_error() == Some(26)) =>
            {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

async fn smoke_test(ffmpeg_bin: &str, encoder: &str) -> bool {
    let mut args: Vec<&str> = vec!["-hide_banner", "-loglevel", "error"];
    match encoder {
        "h264_qsv" => args.extend(["-init_hw_device", "qsv=hw", "-filter_hw_device", "hw"]),
        "h264_vaapi" => args.extend(["-vaapi_device", crate::args::VAAPI_RENDER_NODE]),
        _ => {}
    }
    args.extend(["-f", "lavfi", "-i", "color=c=black:s=64x64:d=0.1"]);
    match encoder {
        "h264_qsv" => args.extend(["-vf", "format=nv12,hwupload=extra_hw_frames=64"]),
        "h264_vaapi" => args.extend(["-vf", "format=nv12,hwupload"]),
        _ => {}
    }
    args.extend(["-c:v", encoder]);
    if encoder == "h264_vaapi" {
        args.extend(["-low_power", "1"]);
    }
    args.extend(["-f", "null", "-"]);
    let Ok(mut cmd) = launch::command(Tool::Ffmpeg, ffmpeg_bin, &args) else {
        return false;
    };
    let result = output_retrying_etxtbsy(&mut cmd).await;
    matches!(result, Ok(out) if out.status.success())
}

/// Probe whether the FULL-hardware VAAPI pipeline (decode → VPP → encode entirely
/// on the iGPU) is usable on this host.
///
/// `tonemap_vaapi` cannot be exercised synthetically — it reads the input's HDR
/// mastering-display metadata and errors on a generated SDR source ("No mastering
/// display data from input") — so we validate the representative VPP+encode chain
/// instead: upload an NV12 surface, run it through `scale_vaapi`, and encode with
/// `h264_vaapi -low_power 1`, exactly as a non-HDR full-HW session does. A working
/// VAAPI VPP scale on Intel iHD implies a working `tonemap_vaapi` (same VPP
/// engine, shipped in the same ffmpeg build), so HDR sessions ride this flag too.
/// Returns `false` on any failure so the session manager keeps the proven
/// software-decode path (and `false` is also returned on a GPU-less host where
/// the `-vaapi_device` open fails).
pub async fn vaapi_full_hw_supported(ffmpeg_bin: &str) -> bool {
    let args = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-vaapi_device",
        crate::args::VAAPI_RENDER_NODE,
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=128x128:d=0.2",
        "-vf",
        "format=nv12,hwupload,scale_vaapi=w=64:h=64:format=nv12",
        "-c:v",
        "h264_vaapi",
        "-low_power",
        "1",
        "-f",
        "null",
        "-",
    ];
    let Ok(mut cmd) = launch::command(Tool::Ffmpeg, ffmpeg_bin, &args) else {
        return false;
    };
    let result = output_retrying_etxtbsy(&mut cmd).await;
    matches!(result, Ok(out) if out.status.success())
}

/// Synthetic source for the opt-in codec probe. 320x240, not the 64x64 the
/// H.264 smoke test uses: hardware HEVC/AV1 encoders reject frames below their
/// minimum coded size (128x128 or larger, per driver).
const REENCODE_PROBE_SOURCE: &str = "color=c=black:s=320x240:r=30:d=0.5";

/// The argv of the boot smoke test for re-encoding to `codec` on `family`: a
/// half-second black clip through the SAME device init, upload filter,
/// encoder options ([`crate::args::push_encoder_tuning`]), rate flags and
/// forced-keyframe expression a real session uses, discarded via `-f null`.
/// Mirroring production is the point: an encoder that merely exists, or that
/// opens but rejects one of our options (an unsupported rate-control mode, a
/// missing low-power entrypoint), must fail HERE and fall back to H.264 at
/// boot rather than crash-loop the first session that picks it.
pub(crate) fn reencode_smoke_args(family: HwEncoder, codec: VideoCodec) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-nostdin"]
        .map(String::from)
        .to_vec();
    let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));
    match family {
        HwEncoder::Vaapi => push(&["-vaapi_device", crate::args::VAAPI_RENDER_NODE]),
        HwEncoder::Qsv => push(&["-init_hw_device", "qsv=hw", "-filter_hw_device", "hw"]),
        _ => {}
    }
    push(&["-f", "lavfi", "-i", REENCODE_PROBE_SOURCE, "-vf"]);
    push(&[match family {
        HwEncoder::Vaapi => "format=nv12,hwupload",
        HwEncoder::Qsv => "format=nv12,hwupload=extra_hw_frames=64",
        _ => "format=yuv420p",
    }]);
    push(&["-c:v", family.encoder_for(codec)]);
    crate::args::push_encoder_tuning(&mut a, family, codec, false);
    let (br, maxrate, bufsize) = crate::args::rate_control(
        codec,
        Some(240),
        None,
        None,
        crate::args::CodecRateRatios::default(),
    );
    a.extend([
        "-b:v".to_string(),
        format!("{br}k"),
        "-maxrate".to_string(),
        format!("{maxrate}k"),
        "-bufsize".to_string(),
        format!("{bufsize}k"),
        "-force_key_frames".to_string(),
        format!("expr:gte(t,n_forced*{})", crate::args::HLS_SEGMENT_SECS),
        "-f".to_string(),
        "null".to_string(),
        "-".to_string(),
    ]);
    a
}

/// Resolve the operator's requested re-encode codecs
/// (`TRANSCODER_REENCODE_CODECS`, in preference order) against what actually
/// encodes on `family`, by running [`reencode_smoke_args`] once per codec.
///
/// A codec that fails is dropped with ONE warning here at boot, and every
/// re-encode that would have used it is H.264 exactly as before the flag.
/// AV1 is only ever probed on a family with a HARDWARE AV1 encoder: CPU AV1
/// (libsvtav1) is far too slow for an on-demand session, so on the CPU and
/// VideoToolbox families an AV1 request is dropped without running anything.
/// Nothing is probed (and nothing is logged) when `requested` is empty, the
/// default.
pub async fn probe_reencode_codecs(
    ffmpeg_bin: &str,
    family: HwEncoder,
    requested: &[VideoCodec],
) -> ReencodePolicy {
    let mut usable = Vec::new();
    for &codec in requested {
        if codec == VideoCodec::H264 || usable.contains(&codec) {
            continue;
        }
        let encoder = family.encoder_for(codec);
        if codec == VideoCodec::Av1 && !family.has_hw_encoder_for(codec) {
            tracing::warn!(
                ?family,
                "AV1 re-encode requested but this encoder family has no hardware AV1 \
                 encoder; live sessions never use CPU AV1, keeping the next codec"
            );
            continue;
        }
        let args = reencode_smoke_args(family, codec);
        let out = match launch::command(Tool::Ffmpeg, ffmpeg_bin, &args) {
            Ok(mut cmd) => output_retrying_etxtbsy(&mut cmd).await,
            Err(e) => Err(e),
        };
        match out {
            Ok(out) if out.status.success() => usable.push(codec),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                tracing::warn!(
                    codec = codec.name(),
                    encoder,
                    status = %out.status,
                    stderr = %stderr.trim().chars().take(600).collect::<String>(),
                    "re-encode codec failed its boot smoke test; falling back to H.264 for it"
                );
            }
            Err(e) => {
                tracing::warn!(
                    codec = codec.name(),
                    encoder,
                    error = %e,
                    "re-encode codec smoke test could not run; falling back to H.264 for it"
                );
            }
        }
    }
    ReencodePolicy::resolve(requested, |c| usable.contains(&c))
}

/// Run `ffmpeg -encoders` and parse the result. Best-effort: any failure to
/// launch ffmpeg yields an empty set (caller falls back to CPU and logs).
pub async fn detect(ffmpeg_bin: &str) -> AvailableEncoders {
    let output = match launch::command(Tool::Ffmpeg, ffmpeg_bin, &["-hide_banner", "-encoders"]) {
        Ok(mut cmd) => output_retrying_etxtbsy(&mut cmd).await,
        Err(e) => Err(e),
    };
    match output {
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stdout);
            AvailableEncoders::parse(&text)
        }
        Err(e) => {
            tracing::warn!(ffmpeg_bin, error = %e, "ffmpeg -encoders probe failed; assuming CPU only");
            AvailableEncoders::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A trimmed, realistic capture of `ffmpeg -encoders` output.
    const FIXTURE: &str = "\
Encoders:
 V..... = Video
 A..... = Audio
 ------
 V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10
 V....D h264_videotoolbox    VideoToolbox H.264 Encoder
 V..... aac                  AAC (Advanced Audio Coding)
 A....D aac                  AAC (Advanced Audio Coding)
";

    const FIXTURE_NVENC_VAAPI: &str = "\
Encoders:
 V....D libx264              libx264 H.264
 V....D h264_nvenc           NVIDIA NVENC H.264 encoder
 V....D h264_vaapi           VAAPI H.264 encoder
 V....D h264_qsv             Intel QSV H.264 encoder
";

    #[test]
    fn parses_videotoolbox_fixture() {
        let e = AvailableEncoders::parse(FIXTURE);
        assert!(e.libx264);
        assert!(e.videotoolbox);
        assert!(!e.nvenc);
        assert!(!e.vaapi);
        assert!(!e.qsv);
    }

    #[test]
    fn parses_nvenc_vaapi_qsv_fixture() {
        let e = AvailableEncoders::parse(FIXTURE_NVENC_VAAPI);
        assert!(e.libx264);
        assert!(e.nvenc);
        assert!(e.vaapi);
        assert!(e.qsv);
        assert!(!e.videotoolbox);
    }

    #[test]
    fn description_only_mention_is_not_a_false_positive() {
        // "h264_nvenc" appears only in a description column, never as a name.
        let txt = " V....D libx264              An encoder that is not h264_nvenc at all\n";
        let e = AvailableEncoders::parse(txt);
        assert!(e.libx264);
        assert!(!e.nvenc, "must match on name token, not description");
    }

    #[test]
    fn resolve_honors_present_encoder() {
        let e = AvailableEncoders::parse(FIXTURE);
        assert_eq!(
            e.resolve(HwEncoder::VideoToolbox),
            (HwEncoder::VideoToolbox, false)
        );
    }

    #[test]
    fn resolve_falls_back_to_cpu_when_absent() {
        let e = AvailableEncoders::parse(FIXTURE);
        // No nvenc in the videotoolbox fixture → fall back to CPU + flag it.
        assert_eq!(e.resolve(HwEncoder::Nvenc), (HwEncoder::Cpu, true));
    }

    #[test]
    fn resolve_cpu_request_never_flags_fallback() {
        let e = AvailableEncoders::parse(FIXTURE);
        assert_eq!(e.resolve(HwEncoder::Cpu), (HwEncoder::Cpu, false));
    }

    #[test]
    fn empty_output_supports_nothing() {
        let e = AvailableEncoders::default();
        assert!(!e.supports(HwEncoder::Cpu));
        assert_eq!(e.resolve(HwEncoder::VideoToolbox), (HwEncoder::Cpu, true));
    }

    // An ffmpeg build with HW encoders but NO libx264 (a misbuilt/minimal
    // image): resolve() still demotes to Cpu, so the missing fallback must be
    // detectable for the boot-time loud failure.
    const FIXTURE_NO_LIBX264: &str = "\
Encoders:
 V....D h264_vaapi           VAAPI H.264 encoder
 A....D aac                  AAC (Advanced Audio Coding)
";

    #[test]
    fn missing_libx264_is_flagged_as_missing_cpu_fallback() {
        let e = AvailableEncoders::parse(FIXTURE_NO_LIBX264);
        assert!(e.vaapi);
        assert!(e.cpu_fallback_missing(), "no libx264 → fallback missing");
        // resolve() still blindly demotes an absent family to Cpu — the pair
        // (resolved == Cpu, cpu_fallback_missing()) is what boot must check.
        assert_eq!(e.resolve(HwEncoder::Nvenc), (HwEncoder::Cpu, true));
        // Builds WITH libx264 are fine.
        assert!(!AvailableEncoders::parse(FIXTURE).cpu_fallback_missing());
    }

    /// Write a fake `ffmpeg` whose `-encoders` output is `body`, for driving
    /// the REAL detect() probe end-to-end without a real ffmpeg.
    fn write_fake_probe(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake_ffmpeg.sh");
        let mut f = std::fs::File::create(&path).unwrap();
        write!(f, "#!/bin/sh\ncat <<'EOF'\n{body}\nEOF\n").unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[tokio::test]
    async fn detect_flags_missing_libx264_via_fake_probe() {
        // End-to-end through the real boot probe: a binary that reports only
        // HW encoders must come back with cpu_fallback_missing() so main.rs
        // can fail loudly instead of resolving to a libx264 that isn't there.
        let tmp = tempfile::tempdir().unwrap();
        let fake = write_fake_probe(tmp.path(), FIXTURE_NO_LIBX264);
        let detected = detect(fake.to_str().unwrap()).await;
        assert!(detected.vaapi, "fake probe output must be parsed");
        assert!(detected.cpu_fallback_missing());

        // And a healthy build through the same path is NOT flagged.
        let ok = write_fake_probe(tmp.path(), FIXTURE);
        // (second file: distinct name to avoid clobbering the running script)
        let ok = {
            let renamed = tmp.path().join("fake_ffmpeg_ok.sh");
            std::fs::rename(&ok, &renamed).unwrap();
            renamed
        };
        let detected_ok = detect(ok.to_str().unwrap()).await;
        assert!(!detected_ok.cpu_fallback_missing());
    }

    #[tokio::test]
    async fn validate_demotes_hw_when_smoke_test_fails() {
        // Point the smoke test at a binary that always exits non-zero (`false`),
        // standing in for an ffmpeg that lists h264_nvenc but cannot open the
        // (absent) GPU. validate() must clear every HW flag so resolve() falls
        // back to CPU — the GPU-less-NAS crash-loop the fix prevents.
        let detected = AvailableEncoders {
            libx264: true,
            videotoolbox: true,
            nvenc: true,
            vaapi: true,
            qsv: true,
        };
        let validated = detected.validate("false").await;
        assert!(!validated.nvenc);
        assert!(!validated.vaapi);
        assert!(!validated.qsv);
        assert!(!validated.videotoolbox);
        // libx264 is CPU and never smoke-tested, so it survives.
        assert!(validated.libx264);
        assert_eq!(validated.resolve(HwEncoder::Nvenc), (HwEncoder::Cpu, true));
    }

    #[tokio::test]
    async fn validate_leaves_undetected_families_off() {
        // validate() only ever clears flags, never sets them: a family that was
        // not detected stays off regardless of the smoke test.
        let detected = AvailableEncoders {
            libx264: true,
            ..Default::default()
        };
        // `true` exits 0, so any smoke test it ran would "pass" — proving we
        // never probe an undetected family.
        let validated = detected.validate("true").await;
        assert!(!validated.nvenc);
        assert!(!validated.videotoolbox);
        assert!(validated.libx264);
    }

    /// The launch check refusing one of these probes would quietly put every
    /// transcode on the CPU: with a program that always succeeds, all pass.
    #[tokio::test]
    async fn the_launch_check_lets_every_hardware_probe_start() {
        let detected = AvailableEncoders {
            libx264: true,
            videotoolbox: true,
            nvenc: true,
            vaapi: true,
            qsv: true,
        };
        let v = detected.validate("true").await;
        assert!(v.videotoolbox && v.nvenc && v.vaapi && v.qsv);
        assert!(vaapi_full_hw_supported("true").await);
    }

    // ── Opt-in HEVC/AV1 re-encode probe ─────────────────────────────────────

    #[test]
    fn reencode_smoke_args_mirror_the_production_encoder_block() {
        let args = |family, codec| reencode_smoke_args(family, codec).join(" ");
        // The deployed shape: hevc_vaapi with the exact session options, so a
        // driver that rejects -low_power / QVBR fails the probe at boot.
        assert_eq!(
            args(HwEncoder::Vaapi, VideoCodec::Hevc),
            "-hide_banner -loglevel error -nostdin -vaapi_device /dev/dri/renderD128 \
             -f lavfi -i color=c=black:s=320x240:r=30:d=0.5 -vf format=nv12,hwupload \
             -c:v hevc_vaapi -low_power 1 -rc_mode QVBR -global_quality 25 -profile:v main \
             -tag:v hvc1 -b:v 1400k -maxrate 2100k -bufsize 4200k \
             -force_key_frames expr:gte(t,n_forced*2) -f null -"
        );
        assert_eq!(
            args(HwEncoder::Vaapi, VideoCodec::Av1),
            "-hide_banner -loglevel error -nostdin -vaapi_device /dev/dri/renderD128 \
             -f lavfi -i color=c=black:s=320x240:r=30:d=0.5 -vf format=nv12,hwupload \
             -c:v av1_vaapi -rc_mode VBR -b:v 1200k -maxrate 1800k -bufsize 3600k \
             -force_key_frames expr:gte(t,n_forced*2) -f null -"
        );
        assert_eq!(
            args(HwEncoder::Qsv, VideoCodec::Hevc),
            "-hide_banner -loglevel error -nostdin -init_hw_device qsv=hw -filter_hw_device hw \
             -f lavfi -i color=c=black:s=320x240:r=30:d=0.5 \
             -vf format=nv12,hwupload=extra_hw_frames=64 -c:v hevc_qsv -preset fast \
             -profile:v main -forced_idr 1 -tag:v hvc1 -b:v 1400k -maxrate 2100k -bufsize 4200k \
             -force_key_frames expr:gte(t,n_forced*2) -f null -"
        );
        assert_eq!(
            args(HwEncoder::Cpu, VideoCodec::Hevc),
            "-hide_banner -loglevel error -nostdin -f lavfi \
             -i color=c=black:s=320x240:r=30:d=0.5 -vf format=yuv420p -c:v libx265 \
             -preset veryfast -profile:v main -forced-idr 1 \
             -x265-params open-gop=0:repeat-headers=1:log-level=error -tag:v hvc1 -b:v 1400k \
             -maxrate 2100k -bufsize 4200k -force_key_frames expr:gte(t,n_forced*2) -f null -"
        );
    }

    #[tokio::test]
    async fn probe_keeps_requested_codecs_whose_smoke_test_passes() {
        use VideoCodec::{Av1, Hevc};
        // `true` exits 0 for any argv: every smoke test that RUNS passes.
        let p = |family, req: Vec<VideoCodec>| async move {
            probe_reencode_codecs("true", family, &req).await.codecs
        };
        assert_eq!(p(HwEncoder::Vaapi, vec![Hevc, Av1]).await, vec![Hevc, Av1]);
        // The operator's order is the preference order.
        assert_eq!(p(HwEncoder::Qsv, vec![Av1, Hevc]).await, vec![Av1, Hevc]);
        assert_eq!(p(HwEncoder::Nvenc, vec![Hevc]).await, vec![Hevc]);
        // Flag off: nothing requested, nothing enabled (and nothing run).
        assert_eq!(p(HwEncoder::Vaapi, vec![]).await, vec![]);
    }

    #[tokio::test]
    async fn probe_never_enables_cpu_av1_for_live_sessions() {
        use VideoCodec::{Av1, Hevc};
        // Even with a binary whose every test "passes": the CPU family (and
        // VideoToolbox, which has no AV1 encoder) keep AV1 off; HEVC stays.
        for family in [HwEncoder::Cpu, HwEncoder::VideoToolbox] {
            let policy = probe_reencode_codecs("true", family, &[Hevc, Av1]).await;
            assert_eq!(policy.codecs, vec![Hevc], "{family:?}");
            let policy = probe_reencode_codecs("true", family, &[Av1]).await;
            assert!(policy.codecs.is_empty(), "{family:?}");
        }
    }

    #[tokio::test]
    async fn probe_falls_back_to_h264_when_the_encoder_fails_or_ffmpeg_is_missing() {
        use VideoCodec::{Av1, Hevc};
        // `false` exits 1: the encoder is listed but does not work here (the
        // Alder Lake av1_vaapi shape). An empty policy is H.264 only.
        for bin in ["false", "/nonexistent/ffmpeg"] {
            let policy = probe_reencode_codecs(bin, HwEncoder::Vaapi, &[Hevc, Av1]).await;
            assert_eq!(policy, ReencodePolicy::h264_only(), "{bin}");
        }
    }

    #[tokio::test]
    async fn probe_keeps_hevc_when_only_av1_fails() {
        use VideoCodec::{Av1, Hevc};
        // A fake ffmpeg that fails exactly when asked for av1_vaapi: the
        // expected NAS result for TRANSCODER_REENCODE_CODECS=hevc,av1.
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fake_ffmpeg_av1_fails.sh");
        let mut f = std::fs::File::create(&path).unwrap();
        write!(
            f,
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = av1_vaapi ] && exit 1; done\nexit 0\n"
        )
        .unwrap();
        f.sync_all().unwrap();
        drop(f);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        let policy =
            probe_reencode_codecs(path.to_str().unwrap(), HwEncoder::Vaapi, &[Hevc, Av1]).await;
        assert_eq!(policy.codecs, vec![Hevc]);
    }
}
