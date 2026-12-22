//! Runtime configuration, read from the environment (`STUDIO_*`).

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    /// Tenants live at `<slug>.<base_domain>`; the bare base domain is the
    /// platform operator's host.
    pub base_domain: String,
    /// Dev mode: honours the `X-Studio-Tenant` header and allows plain-http
    /// cookies. NEVER set in production.
    pub dev_mode: bool,
    /// `Secure` + `__Host-` cookies. On unless dev mode.
    pub secure_cookies: bool,
    /// Trust the last `X-Forwarded-For` hop for rate limiting (set only
    /// behind a proxy that overwrites the header).
    pub trust_proxy: bool,
    pub data_dir: PathBuf,
    /// Platform operator bearer token. `None` disables the operator API.
    pub operator_token: Option<String>,
    /// Auth attempts allowed per window per (tenant, client) and (tenant, email).
    pub auth_rate_max: u32,
    pub auth_rate_window_secs: u64,
    pub session_ttl_secs: i64,
    pub max_upload_bytes: u64,
    pub package_concurrency: usize,
    pub ffmpeg_bin: String,
    pub ffprobe_bin: String,
    pub x264_preset: String,
    /// Argon2id cost. Production default follows OWASP (19 MiB, t=2, p=1).
    pub argon2_m_kib: u32,
    pub argon2_t: u32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            base_domain: "localhost".into(),
            dev_mode: false,
            secure_cookies: true,
            trust_proxy: false,
            data_dir: PathBuf::from("./studio-data"),
            operator_token: None,
            auth_rate_max: 10,
            auth_rate_window_secs: 300,
            session_ttl_secs: 30 * 86_400,
            max_upload_bytes: 20 * 1024 * 1024 * 1024,
            package_concurrency: 1,
            ffmpeg_bin: "ffmpeg".into(),
            ffprobe_bin: "ffprobe".into(),
            x264_preset: "veryfast".into(),
            argon2_m_kib: 19_456,
            argon2_t: 2,
        }
    }
}

fn env_bool(name: &str) -> bool {
    matches!(
        std::env::var(name).ok().as_deref().map(str::trim),
        Some("1") | Some("true") | Some("yes")
    )
}

fn env_parse<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

impl Config {
    pub fn from_env() -> Self {
        let d = Config::default();
        let dev_mode = env_bool("STUDIO_DEV");
        Config {
            base_domain: std::env::var("STUDIO_BASE_DOMAIN")
                .ok()
                .map(|s| s.trim().trim_matches('.').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or(d.base_domain),
            dev_mode,
            secure_cookies: !dev_mode,
            trust_proxy: env_bool("STUDIO_TRUST_PROXY"),
            data_dir: std::env::var("STUDIO_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or(d.data_dir),
            operator_token: std::env::var("STUDIO_OPERATOR_TOKEN")
                .ok()
                .filter(|t| t.len() >= 24),
            auth_rate_max: env_parse("STUDIO_AUTH_RATE_MAX").unwrap_or(d.auth_rate_max),
            auth_rate_window_secs: env_parse("STUDIO_AUTH_RATE_WINDOW_SECS")
                .unwrap_or(d.auth_rate_window_secs),
            session_ttl_secs: d.session_ttl_secs,
            max_upload_bytes: env_parse("STUDIO_MAX_UPLOAD_BYTES").unwrap_or(d.max_upload_bytes),
            package_concurrency: env_parse("STUDIO_PACKAGE_CONCURRENCY")
                .filter(|n| *n > 0)
                .unwrap_or(d.package_concurrency),
            ffmpeg_bin: std::env::var("STUDIO_FFMPEG_BIN").unwrap_or(d.ffmpeg_bin),
            ffprobe_bin: std::env::var("STUDIO_FFPROBE_BIN").unwrap_or(d.ffprobe_bin),
            x264_preset: std::env::var("STUDIO_X264_PRESET").unwrap_or(d.x264_preset),
            argon2_m_kib: d.argon2_m_kib,
            argon2_t: d.argon2_t,
        }
    }
}
