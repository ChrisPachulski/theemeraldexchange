//! `softtuner`: run the software test tuner from a JSON config and/or flags.

use std::path::{Path, PathBuf};

use softtuner::{Channel, Config, FaultPlan, Join, Tuner};

const USAGE: &str = "\
softtuner: a software HDHomeRun for tests. Replays recorded MPEG-TS files as
endless real-time broadcasts and injects scripted faults. Never a real tuner.

USAGE:
  softtuner [--config tuner.json] [flags]

FLAGS (each overrides the config file):
  --config FILE          JSON config (see crates/softtuner/README.md)
  --channel SPEC         add a channel; repeatable. SPEC is
                         NUMBER=NAME=FILE[=VIDEO[=AUDIO[=hd|sd[=drm]]]]
                         e.g. 5.1=TEST-HD=/tmp/a.ts=MPEG2=AC3=hd
  --faults FILE          JSON fault plan (replaces the config's)
  --log FILE             ground-truth JSONL log (appended)
  --bind ADDR            bind address (default 127.0.0.1)
  --http-port N          discover/lineup/status + Xtream (device: 80; 0 = any free)
  --stream-port N        /auto/v... streams (device: 5004; 0 = any free)
  --discovery-port N|off UDP discovery (device: 65001)
  --tuners N             tuner count
  --device-id HEX8       device id
  --scan-seconds S       how long a simulated scan takes
  --join live|file_start where a new viewer starts in the loop (default live)
  -h, --help
";

fn parse_channel(spec: &str) -> Result<Channel, String> {
    let parts: Vec<&str> = spec.split('=').collect();
    if parts.len() < 3 || parts.len() > 7 {
        return Err(format!(
            "--channel {spec:?}: want NUMBER=NAME=FILE[=VIDEO[=AUDIO[=hd|sd[=drm]]]]"
        ));
    }
    let mut c = Channel::new(parts[0], parts[1], parts[2]);
    if let Some(v) = parts.get(3) {
        c.video_codec = (*v).to_string();
    }
    if let Some(a) = parts.get(4) {
        c.audio_codec = (*a).to_string();
    }
    c.hd = match parts.get(5).copied() {
        None | Some("hd") => true,
        Some("sd") => false,
        Some(o) => return Err(format!("--channel {spec:?}: {o:?} is not hd or sd")),
    };
    c.drm = match parts.get(6).copied() {
        None => false,
        Some("drm") => true,
        Some(o) => return Err(format!("--channel {spec:?}: {o:?} is not drm")),
    };
    Ok(c)
}

fn config(args: &[String]) -> Result<Option<Config>, String> {
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag == "-h" || flag == "--help" {
            return Ok(None);
        }
        let value = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        pairs.push((flag, value));
    }
    let mut cfg = match pairs.iter().find(|(f, _)| *f == "--config") {
        Some((_, path)) => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            let dir = Path::new(path).parent().unwrap_or(Path::new("."));
            Config::from_json(&text, dir)?
        }
        None => Config::default(),
    };
    let num = |flag: &str, v: &str| {
        v.parse::<u16>()
            .map_err(|_| format!("{flag} {v:?} is not a port"))
    };
    for (flag, value) in pairs {
        match flag {
            "--config" => {}
            "--channel" => cfg.channels.push(parse_channel(value)?),
            "--faults" => {
                let text = std::fs::read_to_string(value).map_err(|e| format!("{value}: {e}"))?;
                cfg.faults = FaultPlan::from_json(&text)?;
            }
            "--log" => cfg.log = Some(PathBuf::from(value)),
            "--bind" => cfg.bind = value.to_string(),
            "--http-port" => cfg.http_port = num(flag, value)?,
            "--stream-port" => cfg.stream_port = num(flag, value)?,
            "--discovery-port" => {
                cfg.discovery_port = match value {
                    "off" => None,
                    v => Some(num(flag, v)?),
                }
            }
            "--tuners" => {
                cfg.tuner_count = value
                    .parse()
                    .map_err(|_| format!("--tuners {value:?} is not a number"))?
            }
            "--device-id" => cfg.device_id = value.to_string(),
            "--scan-seconds" => {
                cfg.scan_seconds = value
                    .parse()
                    .map_err(|_| format!("--scan-seconds {value:?} is not a number"))?
            }
            "--join" => {
                cfg.join = match value {
                    "live" => Join::Live,
                    "file_start" => Join::FileStart,
                    o => return Err(format!("--join {o:?} is not live or file_start")),
                }
            }
            other => return Err(format!("unknown flag {other}\n\n{USAGE}")),
        }
    }
    cfg.exit_on_die = true;
    if cfg.channels.is_empty() {
        return Err(format!(
            "no channels: give --config or --channel\n\n{USAGE}"
        ));
    }
    Ok(Some(cfg))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = match config(&args) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => {
            print!("{USAGE}");
            return;
        }
        Err(e) => {
            eprintln!("softtuner: {e}");
            std::process::exit(2);
        }
    };
    let handle = match Tuner::start(cfg).await {
        Ok(h) => h,
        Err(e) => {
            eprintln!("softtuner: {e}");
            std::process::exit(1);
        }
    };
    println!("softtuner up (TEST TUNER: made-up broadcasts, scripted faults)");
    println!("  device   {}/discover.json", handle.http_base());
    println!("  lineup   {}/lineup.json", handle.http_base());
    match handle.discovery_port() {
        Some(p) => println!("  discover udp port {p}"),
        None => println!("  discover udp off"),
    }
    let x = &handle.config().xtream;
    println!(
        "  xtream   {}/player_api.php?username={}&password={}",
        handle.http_base(),
        x.username,
        x.password
    );
    for (c, info) in handle.config().channels.iter().zip(handle.media_info()) {
        match info {
            Some(i) => println!(
                "  {:<6} {:<12} {}  ({:.3} s loop from {}, {:.2} Mb/s, mux squeezed {:.1} ms)",
                c.guide_number,
                c.guide_name,
                handle.stream_url(&c.guide_number),
                i.duration_secs,
                i.duration_from,
                i.bitrate as f64 / 1e6,
                i.retimed_ms
            ),
            None => println!(
                "  {:<6} {:<12} (DRM entry: never tunes)",
                c.guide_number, c.guide_name
            ),
        }
    }
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    handle.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn flags_build_a_config() {
        let cfg = config(&args(&[
            "--channel",
            "5.1=TEST-HD=/tmp/a.ts",
            "--channel",
            "9.2=TEST-SD=/tmp/b.ts=MPEG2=AC3=sd",
            "--tuners",
            "3",
            "--http-port",
            "8080",
            "--discovery-port",
            "off",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(
            (cfg.tuner_count, cfg.http_port, cfg.discovery_port),
            (3, 8080, None)
        );
        assert_eq!(cfg.channels.len(), 2);
        assert!(cfg.channels[0].hd && !cfg.channels[1].hd);
        assert!(cfg.exit_on_die);
        assert!(config(&args(&["--tuners"])).is_err());
        assert!(config(&args(&["--bogus", "1"])).is_err());
        assert!(config(&args(&[])).is_err(), "no channels");
        assert!(config(&args(&["--help"])).unwrap().is_none());
    }
}
