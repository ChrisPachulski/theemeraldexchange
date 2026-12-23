//! Env config for the iptv service. Names and defaults are the ones
//! `server/env.ts` used, so the same `.env` keys carry over. Raw `??` defaults stay
//! raw (an empty value is kept), `opt()` ones treat empty as unset, and a
//! positive-int typo fails the boot instead of becoming NaN.

pub use media_core::config::PrincipalMode;

/// Secrets shorter than this, or a known placeholder, refuse a production boot
/// (mirrors `server/services/secrets.ts`).
const SECRET_MIN_LEN: usize = 32;
const SECRET_PLACEHOLDERS: &[&str] = &[
    "changeme",
    "change-me",
    "change_me",
    "placeholder",
    "secret",
    "password",
    "test",
    "test-secret",
    "replaceme",
    "replace-me",
    "replace_me",
    "your-secret-here",
    "session-secret",
];

/// Aggregated iptv-org EPG (epgshare01).
pub const DEFAULT_EXTERNAL_EPG_URL: &str =
    "https://epgshare01.online/epgshare01/epg_ripper_ALL_SOURCES1.xml.gz";

#[derive(Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub xtream_host: String,
    pub xtream_username: String,
    pub xtream_password: String,
    /// HDHomeRun-class tuners to use: `host[:port]` each (HDHOMERUN_HOSTS).
    pub hdhomerun_hosts: Vec<String>,
    /// Also look for tuners by UDP broadcast, at boot and periodically
    /// (HDHOMERUN_DISCOVER=1, off otherwise).
    pub hdhomerun_discover: bool,
    /// Tune whole frequencies where that works (IPTV_TUNER_WHOLE=1, off
    /// otherwise): see tuner/carrier.rs.
    pub iptv_tuner_whole: bool,
    /// Warm tuners per device at most (IPTV_TUNER_WARM, 0 turns warming off),
    /// and tuners never used for it (IPTV_TUNER_WARM_SPARE).
    pub iptv_tuner_warm: u64,
    pub iptv_tuner_warm_spare: u64,
    /// Each tuned channel's in-memory ring: seconds kept, MiB at most, and MiB
    /// at most while a recording lags behind.
    pub iptv_tuner_ring_secs: u64,
    pub iptv_tuner_ring_mb: u64,
    pub iptv_tuner_ring_recording_mb: u64,
    /// Highest picture of a tuner channel; 0 lets the CPU budget decide
    /// between 1080 and 720 lines (IPTV_TUNER_MAX_HEIGHT).
    pub iptv_tuner_max_height: u64,
    pub iptv_db_path: String,
    pub iptv_epg_path: String,
    /// Third-party XMLTV feeds layered under the provider's (iptv-org via
    /// epgshare01). Unset or blank means the default; a list of only commas
    /// means none.
    pub iptv_external_epg_urls: Vec<String>,
    pub iptv_max_concurrent_streams: u64,
    pub iptv_max_upstream_connections: u64,
    pub iptv_feed_check: bool,
    /// Channels that deliver evenly may start early (remux::delivery).
    pub iptv_early_start: bool,
    pub iptv_feed_sweep_hours_utc: String,
    pub iptv_stream_token_ttl_secs: u64,
    pub iptv_live_token_ttl_secs: u64,
    pub iptv_ondemand_token_ttl_secs: u64,
    pub iptv_list_timeout_ms: u64,
    pub iptv_manifest_fetch_timeout_ms: u64,
    pub iptv_manifest_max_bytes: u64,
    pub iptv_sync_cron: String,
    pub iptv_remux_tmp_dir: String,
    /// The ffmpeg the live remux spawns (tests point it at a stub).
    pub iptv_ffmpeg_bin: String,
    pub iptv_reencode_preset: String,
    pub iptv_reencode_threads: u64,
    pub iptv_reencode_max_height: u64,
    pub iptv_disabled: bool,
    pub dvr_enabled: bool,
    pub dvr_dir: String,
    /// Ad break detection on finished recordings (`AD_DETECT=1` turns it on;
    /// off until it has been scored on real recordings, and it only ever runs
    /// with DVR on).
    pub ad_detect: bool,
    /// Wall-clock limit on one recording's decode, not counting time paused.
    pub ad_detect_timeout_secs: u64,
    /// A break below this confidence (0.5-1) is not written.
    pub ad_detect_min_confidence: f64,
    /// Nightly iptv.db snapshots (DB_BACKUP_*, the backend's knobs for its own DBs).
    pub db_backup_dir: String,
    pub db_backup_keep: u64,
    pub db_backup_cron: String,
    /// The DVR schedule/delete bucket (ARR_MUTATE_RATE_*, shared with the
    /// arr mutate routes in Hono).
    pub arr_mutate_rate_capacity: u64,
    pub arr_mutate_rate_refill: u64,
    pub arr_mutate_rate_interval_ms: u64,
    pub stream_token_secret: String,
    pub internal_principal_secret: Option<String>,
    /// Internal-principal posture, shared with media-core and the transcoder
    /// (`MEDIA_INTERNAL_PRINCIPAL_MODE`, compose defaults it to enforce).
    pub principal_mode: PrincipalMode,
    pub allowed_origins: Vec<String>,
    /// `USE_LOCAL_RECOMMENDER=1`: a qualifying watch is posted as `watched`.
    pub use_local_recommender: bool,
    pub recommender_url: String,
    pub recommender_event_secret: Option<String>,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Build from any key lookup, so tests never touch process env.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let raw = |k: &str, d: &str| get(k).unwrap_or_else(|| d.to_string());
        let opt = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let pos = |k: &str, d: u64| -> Result<u64, String> {
            match opt(k) {
                None => Ok(d),
                Some(v) => v.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| {
                    format!("Invalid env var {k}: expected a positive integer, got {v:?}")
                }),
            }
        };
        // Like `pos`, but 0 is a value ("off").
        let nat = |k: &str, d: u64| -> Result<u64, String> {
            match opt(k) {
                None => Ok(d),
                Some(v) => v.parse::<u64>().map_err(|_| {
                    format!("Invalid env var {k}: expected zero or a positive integer, got {v:?}")
                }),
            }
        };
        let flag = |k: &str| matches!(get(k).as_deref(), Some("1" | "true"));
        let on = |k: &str| {
            matches!(
                opt(k).map(|v| v.trim().to_ascii_lowercase()).as_deref(),
                Some("1" | "true" | "on" | "yes")
            )
        };
        let is_prod = get("NODE_ENV").as_deref() == Some("production");

        let stream_token_secret = get("STREAM_TOKEN_SECRET")
            .filter(|v| !v.trim().is_empty())
            .ok_or("Missing required env var: STREAM_TOKEN_SECRET")?;
        let internal_principal_secret = get("INTERNAL_PRINCIPAL_SECRET").filter(|v| !v.is_empty());
        if is_prod && internal_principal_secret.is_none() {
            return Err("Missing required env var: INTERNAL_PRINCIPAL_SECRET".into());
        }
        if is_prod {
            check_secret("STREAM_TOKEN_SECRET", &stream_token_secret)?;
            if let Some(s) = &internal_principal_secret {
                check_secret("INTERNAL_PRINCIPAL_SECRET", s)?;
            }
        }
        let principal_mode =
            PrincipalMode::parse(&get("MEDIA_INTERNAL_PRINCIPAL_MODE").unwrap_or_default())?;
        if principal_mode == PrincipalMode::Enforce && internal_principal_secret.is_none() {
            return Err(
                "principal_mode=enforce requires INTERNAL_PRINCIPAL_SECRET to be set".into(),
            );
        }
        if internal_principal_secret.as_deref() == Some(stream_token_secret.as_str()) {
            return Err(
                "STREAM_TOKEN_SECRET and INTERNAL_PRINCIPAL_SECRET must be distinct".into(),
            );
        }

        Ok(Config {
            host: raw("IPTV_HOST", "127.0.0.1"),
            port: pos("IPTV_PORT", 8004)?
                .try_into()
                .map_err(|_| "Invalid env var IPTV_PORT: out of range".to_string())?,
            xtream_host: raw("XTREAM_HOST", ""),
            xtream_username: raw("XTREAM_USERNAME", ""),
            xtream_password: raw("XTREAM_PASSWORD", ""),
            hdhomerun_hosts: opt("HDHOMERUN_HOSTS")
                .map(|v| {
                    v.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
            hdhomerun_discover: on("HDHOMERUN_DISCOVER"),
            iptv_tuner_warm: nat("IPTV_TUNER_WARM", 3)?,
            iptv_tuner_whole: on("IPTV_TUNER_WHOLE"),
            iptv_tuner_warm_spare: nat("IPTV_TUNER_WARM_SPARE", 0)?,
            iptv_tuner_ring_secs: pos("IPTV_TUNER_RING_SECS", 10)?,
            iptv_tuner_ring_mb: pos("IPTV_TUNER_RING_MB", 32)?,
            iptv_tuner_ring_recording_mb: pos("IPTV_TUNER_RING_RECORDING_MB", 96)?,
            iptv_tuner_max_height: nat("IPTV_TUNER_MAX_HEIGHT", 0)?,
            iptv_db_path: raw("IPTV_DB_PATH", "./data/iptv.db"),
            iptv_epg_path: opt("IPTV_EPG_PATH").unwrap_or_else(|| "/xmltv.php".into()),
            iptv_external_epg_urls: match opt("IPTV_EXTERNAL_EPG_URLS") {
                None => vec![DEFAULT_EXTERNAL_EPG_URL.to_string()],
                Some(v) => v
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect(),
            },
            iptv_max_concurrent_streams: pos("IPTV_MAX_CONCURRENT_STREAMS", 4)?,
            iptv_max_upstream_connections: pos("IPTV_MAX_UPSTREAM_CONNECTIONS", 2)?,
            iptv_feed_check: get("IPTV_FEED_CHECK").as_deref() != Some("0"),
            iptv_early_start: get("IPTV_EARLY_START").as_deref() == Some("1"),
            iptv_feed_sweep_hours_utc: raw("IPTV_FEED_SWEEP_HOURS_UTC", "9-15"),
            iptv_stream_token_ttl_secs: pos("IPTV_STREAM_TOKEN_TTL_SECS", 300)?,
            iptv_live_token_ttl_secs: pos("IPTV_LIVE_TOKEN_TTL_SECS", 43_200)?,
            iptv_ondemand_token_ttl_secs: pos("IPTV_ONDEMAND_TOKEN_TTL_SECS", 21_600)?,
            iptv_list_timeout_ms: pos("IPTV_LIST_TIMEOUT_MS", 30_000)?,
            iptv_manifest_fetch_timeout_ms: pos("IPTV_MANIFEST_FETCH_TIMEOUT_MS", 10_000)?,
            iptv_manifest_max_bytes: pos("IPTV_MANIFEST_MAX_BYTES", 2 * 1024 * 1024)?,
            iptv_sync_cron: raw("IPTV_SYNC_CRON", "0 */6 * * *"),
            iptv_remux_tmp_dir: raw("IPTV_REMUX_TMP_DIR", "/tmp/iptv-remux"),
            iptv_ffmpeg_bin: raw("IPTV_FFMPEG_BIN", "ffmpeg"),
            iptv_reencode_preset: raw("IPTV_REENCODE_PRESET", "veryfast"),
            iptv_reencode_threads: pos("IPTV_REENCODE_THREADS", 2)?,
            iptv_reencode_max_height: pos("IPTV_REENCODE_MAX_HEIGHT", 1080)?,
            iptv_disabled: flag("IPTV_DISABLED"),
            dvr_enabled: flag("DVR_ENABLED"),
            dvr_dir: raw("DVR_DIR", "./data/recordings"),
            ad_detect: flag("AD_DETECT"),
            ad_detect_timeout_secs: pos("AD_DETECT_TIMEOUT_SECS", 7200)?,
            ad_detect_min_confidence: match opt("AD_DETECT_MIN_CONFIDENCE") {
                None => 0.8,
                Some(v) => v
                    .parse::<f64>()
                    .ok()
                    .filter(|c| (0.5..=1.0).contains(c))
                    .ok_or_else(|| {
                        format!(
                            "Invalid env var AD_DETECT_MIN_CONFIDENCE: expected 0.5-1, got {v:?}"
                        )
                    })?,
            },
            db_backup_dir: raw("DB_BACKUP_DIR", "./data/backups"),
            db_backup_keep: pos("DB_BACKUP_KEEP", 7)?,
            db_backup_cron: raw("DB_BACKUP_CRON", "30 3 * * *"),
            arr_mutate_rate_capacity: pos("ARR_MUTATE_RATE_CAPACITY", 12)?,
            arr_mutate_rate_refill: pos("ARR_MUTATE_RATE_REFILL", 12)?,
            arr_mutate_rate_interval_ms: pos("ARR_MUTATE_RATE_INTERVAL_MS", 60_000)?,
            stream_token_secret,
            internal_principal_secret,
            principal_mode,
            allowed_origins: get("ALLOWED_ORIGINS")
                .map(|v| {
                    v.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
            use_local_recommender: get("USE_LOCAL_RECOMMENDER").as_deref() == Some("1"),
            recommender_url: opt("RECOMMENDER_URL").unwrap_or_else(|| {
                if is_prod {
                    "http://recommender:8000".into()
                } else {
                    "http://localhost:8000".into()
                }
            }),
            recommender_event_secret: opt("RECOMMENDER_EVENT_SECRET"),
        })
    }

    /// The tuner source runs only where one was asked for: named hosts, or
    /// discovery turned on. Otherwise nothing is sent on the home network.
    pub fn tuners_enabled(&self) -> bool {
        !self.iptv_disabled && (self.hdhomerun_discover || !self.hdhomerun_hosts.is_empty())
    }

    /// The catalog sync and its scheduler only run with provider creds set and
    /// the deployment gate open (server/index.ts registers the cron the same way).
    pub fn sync_enabled(&self) -> bool {
        !self.iptv_disabled
            && !self.xtream_host.is_empty()
            && !self.xtream_username.is_empty()
            && !self.xtream_password.is_empty()
    }
}

fn check_secret(name: &str, value: &str) -> Result<(), String> {
    if SECRET_PLACEHOLDERS.contains(&value.to_lowercase().as_str()) {
        return Err(format!("{name} looks like a placeholder value"));
    }
    if value.len() < SECRET_MIN_LEN {
        return Err(format!(
            "{name} is too short for production ({} chars)",
            value.len()
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_config(pairs: &[(&str, &str)]) -> Config {
    let mut map: std::collections::HashMap<String, String> =
        // No test reaches epgshare01: external feeds are opt-in per test.
        [
            ("STREAM_TOKEN_SECRET", "s".repeat(40)),
            ("IPTV_EXTERNAL_EPG_URLS", ",".to_string()),
        ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
    for (k, v) in pairs {
        map.insert(k.to_string(), v.to_string());
    }
    Config::from_lookup(|k| map.get(k).cloned()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_env_ts() {
        let c = test_config(&[]);
        assert_eq!(c.iptv_db_path, "./data/iptv.db");
        assert_eq!(c.iptv_sync_cron, "0 */6 * * *");
        assert_eq!(c.iptv_list_timeout_ms, 30_000);
        assert_eq!(c.iptv_max_upstream_connections, 2);
        assert!(c.iptv_feed_check && !c.iptv_disabled && !c.dvr_enabled);
        assert!(!c.iptv_early_start, "off unless asked for");
        assert!(!c.sync_enabled(), "no creds, no sync");
        assert!(c.hdhomerun_hosts.is_empty() && !c.tuners_enabled());
        let t = test_config(&[("HDHOMERUN_HOSTS", " 127.0.0.1:8080 ,, tuner.lan ")]);
        assert_eq!(t.hdhomerun_hosts, ["127.0.0.1:8080", "tuner.lan"]);
        assert!(t.tuners_enabled() && !t.sync_enabled());
        assert_eq!((c.iptv_tuner_warm, c.iptv_tuner_ring_secs), (3, 10));
        let off = test_config(&[("IPTV_TUNER_WARM", "0")]);
        assert_eq!((off.iptv_tuner_warm, off.iptv_tuner_max_height), (0, 0));
        assert!(!off.iptv_tuner_whole);
        for (v, on) in [("1", true), ("true", true), ("ON", true), ("yes", true)]
            .into_iter()
            .chain([
                ("0", false),
                ("false", false),
                ("off", false),
                ("no", false),
            ])
        {
            let c = test_config(&[("IPTV_TUNER_WHOLE", v)]);
            assert_eq!(c.iptv_tuner_whole, on, "{v}");
        }
        let unset = Config::from_lookup(|k| (k == "STREAM_TOKEN_SECRET").then(|| "s".repeat(40)));
        let unset = unset.unwrap();
        assert!(!unset.hdhomerun_discover, "discovery is asked for");
        assert!(!unset.tuners_enabled(), "nothing set, nothing scanned");
        assert!(test_config(&[("HDHOMERUN_DISCOVER", "1")]).tuners_enabled());
        let c = test_config(&[
            ("XTREAM_HOST", "http://p"),
            ("XTREAM_USERNAME", "u"),
            ("XTREAM_PASSWORD", "p"),
        ]);
        assert!(c.sync_enabled());
    }

    #[test]
    fn external_epg_urls_parse_like_env_ts() {
        let urls = |v: &str| test_config(&[("IPTV_EXTERNAL_EPG_URLS", v)]).iptv_external_epg_urls;
        assert_eq!(urls("   "), vec![DEFAULT_EXTERNAL_EPG_URL]);
        assert_eq!(
            urls(" https://a/x.xml , , https://b/y.xml.gz "),
            vec!["https://a/x.xml", "https://b/y.xml.gz"]
        );
        assert!(urls(",").is_empty());
        let unset = Config::from_lookup(|k| (k == "STREAM_TOKEN_SECRET").then(|| "s".repeat(40)));
        assert_eq!(
            unset.unwrap().iptv_external_epg_urls,
            vec![DEFAULT_EXTERNAL_EPG_URL]
        );
    }

    #[test]
    fn bad_positive_int_and_weak_prod_secret_fail_the_boot() {
        let get = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert!(
            Config::from_lookup(get(&[
                ("STREAM_TOKEN_SECRET", "x"),
                ("IPTV_LIST_TIMEOUT_MS", "abc")
            ]))
            .is_err()
        );
        assert!(
            Config::from_lookup(get(&[
                ("STREAM_TOKEN_SECRET", "x"),
                ("IPTV_LIST_TIMEOUT_MS", "0")
            ]))
            .is_err()
        );
        assert!(
            Config::from_lookup(get(&[])).is_err(),
            "STREAM_TOKEN_SECRET is required"
        );
        assert!(
            Config::from_lookup(get(&[
                ("NODE_ENV", "production"),
                ("STREAM_TOKEN_SECRET", "short"),
                (
                    "INTERNAL_PRINCIPAL_SECRET",
                    "0123456789abcdef0123456789abcdef"
                ),
            ]))
            .is_err()
        );
    }
}
