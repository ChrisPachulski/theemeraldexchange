//! `emerald-updater` — the updater as a standalone command, usable before it
//! is wired into the server.
//!
//!   emerald-updater --config updater.json check     what is available
//!   emerald-updater --config updater.json apply     update now (goes back by itself if unhealthy)
//!   emerald-updater --config updater.json rollback --yes  go back to the previous version
//!   emerald-updater --config updater.json status    what is installed / pending / skipped
//!   emerald-updater --config updater.json run [--interval SECS]   check on a schedule
//!
//! In the updater container (see `resident`; everything comes from the image,
//! the environment and the install folder's .env, not from a config file):
//!
//!   emerald-updater resident    keep this household's server up to date
//!   emerald-updater selftest    can this image do that here? (exit 4: no key)
//!   emerald-updater handoff     put the new updater in the old one's place
//!   emerald-updater fetch URL   print a file, from a container with no rights
//!
//! Exit: 0 done · 1 error · 3 the new version was sent back.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use emerald_updater::driver::Driver;
use emerald_updater::driver::binary::BinaryDriver;
use emerald_updater::driver::compose::ComposeDriver;
use emerald_updater::{
    Check, CommandHealth, Config, Error, HealthCheck, HttpHealth, Outcome, PublicKey, Updater,
    UrlSource, resident,
};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    manifest_url: String,
    #[serde(default)]
    product: Option<String>,
    /// Base64 raw keys or PEM text.
    #[serde(default)]
    public_keys: Vec<String>,
    /// File holding one key (PEM or base64), relative to the config file.
    #[serde(default)]
    public_key_file: Option<PathBuf>,
    state_dir: PathBuf,
    #[serde(default)]
    current_version: Option<String>,
    driver: DriverConfig,
    #[serde(default)]
    health: HealthConfig,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum DriverConfig {
    Binary {
        install_path: PathBuf,
        target: String,
        #[serde(default)]
        restart_cmd: Option<Vec<String>>,
    },
    Compose {
        dir: PathBuf,
        /// Which compose file is installed; found by itself unless both are there.
        #[serde(default)]
        file: Option<String>,
        #[serde(default)]
        compose_cmd: Option<Vec<String>>,
    },
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct HealthConfig {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    version_url: Option<String>,
    #[serde(default)]
    command: Option<Vec<String>>,
    #[serde(default)]
    deadline_secs: Option<f64>,
    #[serde(default)]
    interval_secs: Option<f64>,
}

const USAGE: &str =
    "usage: emerald-updater --config FILE <check|apply|rollback|status|run [--interval SECS]>";

fn build(config_path: &Path) -> Result<Updater, Error> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|e| Error::Config(format!("{}: {e}", config_path.display())))?;
    let fc: FileConfig = serde_json::from_str(&text)
        .map_err(|e| Error::Config(format!("{}: {e}", config_path.display())))?;
    let base = config_path.parent().unwrap_or(Path::new("."));

    let mut keys = Vec::new();
    for k in &fc.public_keys {
        keys.push(PublicKey::parse(k)?);
    }
    if let Some(f) = &fc.public_key_file {
        let p = if f.is_absolute() {
            f.clone()
        } else {
            base.join(f)
        };
        let t = std::fs::read_to_string(&p)
            .map_err(|e| Error::Config(format!("{}: {e}", p.display())))?;
        keys.push(PublicKey::parse(&t)?);
    }

    let mut cfg = Config::new(fc.manifest_url, fc.state_dir, keys);
    if let Some(p) = fc.product {
        cfg.product = p;
    }
    cfg.current_version = fc.current_version;
    if let Some(s) = fc.health.deadline_secs {
        cfg.health_deadline = Duration::from_secs_f64(s);
    }
    if let Some(s) = fc.health.interval_secs {
        cfg.health_interval = Duration::from_secs_f64(s);
    }

    let driver: Box<dyn Driver> = match fc.driver {
        DriverConfig::Binary {
            install_path,
            target,
            restart_cmd,
        } => {
            let mut d = BinaryDriver::new(install_path, target);
            if let Some(c) = restart_cmd {
                d = d.with_restart_cmd(c);
            }
            Box::new(d)
        }
        DriverConfig::Compose {
            dir,
            file,
            compose_cmd,
        } => {
            let mut d = match file {
                Some(f) => ComposeDriver::new(dir).with_file(f),
                None => ComposeDriver::detect(dir)?,
            };
            if let Some(c) = compose_cmd {
                d = d.with_compose_cmd(c);
            }
            Box::new(d)
        }
    };

    let health: Box<dyn HealthCheck> = match (fc.health.command, fc.health.url) {
        (Some(argv), _) => Box::new(CommandHealth { argv }),
        (None, Some(url)) => Box::new(HttpHealth::new(url, fc.health.version_url)),
        (None, None) => {
            return Err(Error::Config(
                "health.url or health.command is required: without a health check there is nothing to go back on".into(),
            ));
        }
    };
    Updater::new(cfg, driver, Box::new(UrlSource::default()), health)
}

fn print_outcome(o: &Outcome) -> u8 {
    match o {
        Outcome::UpToDate { current } => {
            println!(
                "up to date ({})",
                current.as_deref().unwrap_or("nothing installed")
            );
            0
        }
        Outcome::SkippedVersion { version, reason } => {
            println!("{version} is available but was sent back before ({reason}); staying put");
            0
        }
        Outcome::Updated { from, to } => {
            println!("updated {} -> {to}", from.as_deref().unwrap_or("(none)"));
            0
        }
        Outcome::WentBack { version, reason } => {
            println!(
                "{version} sent back: {reason}. The previous version is live again; {version} will not be retried."
            );
            3
        }
        Outcome::Waiting { version, reason } => {
            println!("{version} is ready and waits: {reason}");
            0
        }
        Outcome::Abandoned { version } => {
            println!("an interrupted update to {version} had not switched anything; dropped it");
            0
        }
    }
}

fn run() -> Result<u8, Error> {
    let mut args = std::env::args().skip(1).peekable();
    match args.peek().map(String::as_str) {
        Some("resident") => resident::Resident::new()?.run(),
        Some("handoff") => return resident::handoff().map(|()| 0),
        Some("selftest") => {
            let ready = resident::selftest()?;
            println!(
                "{}",
                if ready {
                    "ready"
                } else {
                    "off: this build carries no release key"
                }
            );
            return Ok(if ready { 0 } else { 4 });
        }
        Some("fetch") => {
            let url = args.nth(1).unwrap_or_default();
            return resident::fetch(&url, &mut std::io::stdout()).map(|()| 0);
        }
        _ => {}
    }
    let mut yes = false;
    let mut config: Option<PathBuf> = None;
    let mut cmd: Option<String> = None;
    let mut interval = 6.0 * 3600.0;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" | "-c" => config = args.next().map(PathBuf::from),
            "--interval" => {
                interval = args
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .ok_or_else(|| Error::Config("--interval needs seconds".into()))?
            }
            "--yes" => yes = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(0);
            }
            other if cmd.is_none() && !other.starts_with('-') => cmd = Some(other.to_string()),
            other => {
                return Err(Error::Config(format!(
                    "unexpected argument {other:?}\n{USAGE}"
                )));
            }
        }
    }
    let (Some(config), Some(cmd)) = (config, cmd) else {
        return Err(Error::Config(USAGE.into()));
    };
    let mut up = build(&config)?;
    match cmd.as_str() {
        "check" => {
            if let Some(o) = up.recover()? {
                print_outcome(&o);
            }
            match up.check()? {
                Check::UpToDate { current } => println!(
                    "up to date ({})",
                    current.as_deref().unwrap_or("nothing installed")
                ),
                Check::Skipped { version, reason } => {
                    println!("{version} is available but skipped: {reason}")
                }
                Check::Available { version, .. } => println!("{version} is available"),
            }
            Ok(0)
        }
        "apply" => Ok(print_outcome(&up.apply()?)),
        "rollback" => {
            if !yes && up.status()?.driver == "compose" {
                return Err(Error::Config(
                    "going back also puts back the databases saved just before the update: \
                     everything done since then is lost. If that is what you want, add --yes"
                        .into(),
                ));
            }
            let o = up.rollback()?;
            print_outcome(&o);
            Ok(0)
        }
        "status" => {
            let s = up.status()?;
            let st = &s.state;
            println!("driver:    {}", s.driver);
            println!(
                "current:   {}",
                st.current
                    .as_ref()
                    .map(|c| c.version.as_str())
                    .unwrap_or("(unknown)")
            );
            println!(
                "previous:  {}",
                st.previous
                    .as_ref()
                    .map(|c| c.version.as_str())
                    .unwrap_or("(none)")
            );
            println!(
                "live sha:  {}",
                s.live_sha256.as_deref().unwrap_or("(nothing installed)")
            );
            match &st.pending {
                Some(p) => println!("pending:   {} ({:?})", p.version, p.phase),
                None => println!("pending:   (none)"),
            }
            match &st.floor {
                Some(f) => println!("floor:     {} @ {}", f.version, f.released_at),
                None => println!("floor:     (none)"),
            }
            for sk in &st.skipped {
                println!("skipped:   {} — {}", sk.version, sk.reason);
            }
            if let Some(e) = &st.last_error {
                println!("last note: {e}");
            }
            Ok(0)
        }
        "run" => {
            let stop = AtomicBool::new(false);
            up.run_scheduled(Duration::from_secs_f64(interval), &stop, |r| match r {
                Ok(o) => {
                    print_outcome(o);
                }
                Err(e) => eprintln!("emerald-updater: {e}"),
            });
            Ok(0)
        }
        other => Err(Error::Config(format!("unknown command {other:?}\n{USAGE}"))),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("emerald-updater: {e}");
            ExitCode::from(1)
        }
    }
}
