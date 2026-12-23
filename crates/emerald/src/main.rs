//! `emerald`: The Emerald Exchange as one program.
//!
//!   emerald --media /path/to/media
//!
//! runs the gateway, media-core, the transcoder, iptv and the recommender in
//! this one process, serves the web app (embedded at build time) and prints
//! the address to open. Nothing else is configured by hand: the secrets are
//! generated on the first start and kept in the data folder, every path
//! defaults into the data folder, and the four internal services listen on
//! loopback ports the OS picks.
//!
//! Each service still reads its settings from the environment, exactly as its
//! own binary does, so any variable the container deployment understands can
//! be exported before starting `emerald` and wins over the default set here.

mod env_setup;
mod spa;
mod tools;

use std::io::{IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

const DEFAULT_PORT: u16 = 3001;
/// Services get this long to drain after the stop signal.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);

const HELP: &str = "\
emerald: The Emerald Exchange media server, as one program.

USAGE:
    emerald --media <FOLDER> [--media <FOLDER>...] [OPTIONS]

    With no --media, the folder saved by an earlier start is used; on a
    terminal, emerald asks for it.

OPTIONS:
    --media <FOLDER>   Folder holding your movies and shows (repeatable).
                       Also: EMERALD_MEDIA (a PATH-style list).
    --data <FOLDER>    Where the databases, secrets and caches live.
                       Also: EMERALD_DATA_DIR. Default: the per-user data
                       folder of this OS.
    --port <PORT>      Port of the web app and API (default 3001; also PORT).
    --bind <ADDRESS>   Address to listen on (default 0.0.0.0: the whole home
                       network; 127.0.0.1 keeps it to this computer).
    --verbose          Log every service at info level (default: errors only;
                       RUST_LOG overrides both).
    --healthcheck      Ask the server already running on --port/PORT whether
                       it is healthy; exit 0 if so (a container HEALTHCHECK
                       that needs no curl in the image).
    --busy [SECS]      Print idle, or busy when something was played in the
                       last SECS (default 600) or a recording is running or
                       about to start. The self-updater asks this.
    --reset-password [NAME]
                       Give the owner (or the named account) a new password
                       and print it. Works while the server is running.
    --passkey-passwords
                       After moving from version 0.9: a password for everyone
                       who signed in with a passkey. Prints them; people who
                       have a password already are left alone.
{IMPORT}    -h, --help         This text.
    -V, --version      The version.

ffmpeg and ffprobe must be installed (on PATH) or sit beside this program.
";

struct Args {
    media: Vec<PathBuf>,
    data: Option<PathBuf>,
    port: Option<u16>,
    bind: IpAddr,
    verbose: bool,
}

enum Parsed {
    Run(Args),
    Print(String),
    /// `--healthcheck`: probe the running server on this port.
    Healthcheck(Option<u16>),
    /// `--busy [SECS]` about this data folder.
    Busy(Option<PathBuf>, Duration),
    /// `--reset-password [NAME]` against this data folder.
    ResetPassword(Option<PathBuf>, Option<String>),
    /// `--passkey-passwords` against this data folder.
    PasskeyPasswords(Option<PathBuf>),
    /// `--import-plex [PATH]` into this data folder.
    ImportPlex(Option<PathBuf>, gateway::plex_import::Options),
}

fn parse_args(argv: impl Iterator<Item = String>) -> Result<Parsed, String> {
    let mut args = Args {
        media: Vec::new(),
        data: None,
        port: None,
        bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        verbose: false,
    };
    let mut healthcheck = false;
    let mut busy: Option<Duration> = None;
    let mut reset: Option<Option<String>> = None;
    let mut passkeys = false;
    let mut import = false;
    let mut plex = gateway::plex_import::Options::default();
    let mut argv = argv.peekable();
    while let Some(arg) = argv.next() {
        // --flag=value and --flag value are both accepted.
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            inline
                .clone()
                .or_else(|| argv.next())
                .ok_or_else(|| format!("{name} needs a value (see --help)"))
        };
        if plex.flag(&flag, || value(&flag))? {
            continue;
        }
        match flag.as_str() {
            "-h" | "--help" => {
                let help = HELP.replace("{IMPORT}", gateway::plex_import::HELP);
                return Ok(Parsed::Print(help));
            }
            "-V" | "--version" => {
                return Ok(Parsed::Print(format!(
                    "emerald {}\n",
                    env!("CARGO_PKG_VERSION")
                )));
            }
            "--media" => args.media.push(PathBuf::from(value("--media")?)),
            "--data" => args.data = Some(PathBuf::from(value("--data")?)),
            "--port" => {
                let raw = value("--port")?;
                args.port = Some(
                    raw.parse()
                        .ok()
                        .filter(|p| *p != 0)
                        .ok_or_else(|| format!("--port: {raw:?} is not a TCP port"))?,
                );
            }
            "--bind" => {
                let raw = value("--bind")?;
                args.bind = raw
                    .parse()
                    .map_err(|_| format!("--bind: {raw:?} is not an IP address"))?;
            }
            "--verbose" => args.verbose = true,
            "--healthcheck" => healthcheck = true,
            "--busy" => {
                let secs = inline.or_else(|| argv.next_if(|a| !a.starts_with('-')));
                busy = Some(match secs {
                    Some(raw) => raw
                        .parse()
                        .map(Duration::from_secs)
                        .map_err(|_| format!("--busy: {raw:?} is not a number of seconds"))?,
                    None => gateway::activity::DEFAULT_IDLE,
                });
            }
            "--reset-password" => {
                reset = Some(inline.or_else(|| argv.next_if(|a| !a.starts_with('-'))));
            }
            "--passkey-passwords" => passkeys = true,
            "--import-plex" => {
                import = true;
                plex.path = inline
                    .or_else(|| argv.next_if(|a| !a.starts_with('-')))
                    .map(PathBuf::from);
            }
            other => return Err(format!("unknown argument {other:?} (see --help)")),
        }
    }
    if import {
        return Ok(Parsed::ImportPlex(args.data, plex));
    }
    if plex != gateway::plex_import::Options::default() {
        return Err(
            "--plex-user, --dry-run, --yes and --plex-old-positions go with --import-plex".into(),
        );
    }
    if healthcheck {
        return Ok(Parsed::Healthcheck(args.port));
    }
    if let Some(idle) = busy {
        return Ok(Parsed::Busy(args.data, idle));
    }
    if passkeys {
        return Ok(Parsed::PasskeyPasswords(args.data));
    }
    if let Some(name) = reset {
        return Ok(Parsed::ResetPassword(args.data, name));
    }
    Ok(Parsed::Run(args))
}

/// The port to use when `--port` was not given: PORT, else the default.
fn port_from_env() -> Result<u16, String> {
    match std::env::var("PORT").ok().filter(|v| !v.trim().is_empty()) {
        Some(raw) => raw
            .trim()
            .parse()
            .map_err(|_| format!("PORT: {raw:?} is not a TCP port")),
        None => Ok(DEFAULT_PORT),
    }
}

/// `emerald --healthcheck`: one blocking `GET /api/health` on loopback.
fn healthcheck(port: Option<u16>) -> Result<(), String> {
    use std::io::Read;
    let port = match port {
        Some(p) => p,
        None => port_from_env()?,
    };
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let timeout = Duration::from_secs(3);
    let mut stream = std::net::TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("not healthy: cannot connect to {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    stream
        .write_all(b"GET /api/health HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .map_err(|e| format!("not healthy: {e}"))?;
    let mut head = [0u8; 32];
    let n = stream
        .read(&mut head)
        .map_err(|e| format!("not healthy: {e}"))?;
    if head[..n].starts_with(b"HTTP/1.0 200") || head[..n].starts_with(b"HTTP/1.1 200") {
        Ok(())
    } else {
        Err(format!(
            "not healthy: {}",
            String::from_utf8_lossy(&head[..n])
                .lines()
                .next()
                .unwrap_or("no answer")
        ))
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(Parsed::Run(args)) => args,
        Ok(Parsed::Print(text)) => {
            print!("{text}");
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Healthcheck(port)) => {
            return match healthcheck(port) {
                Ok(()) => ExitCode::SUCCESS,
                Err(msg) => {
                    eprintln!("emerald: {msg}");
                    ExitCode::FAILURE
                }
            };
        }
        Ok(Parsed::Busy(data, idle)) => {
            return match busy(data.as_deref(), idle) {
                Ok(what) => {
                    println!("{what}");
                    ExitCode::SUCCESS
                }
                Err(msg) => {
                    eprintln!("emerald: {msg}");
                    ExitCode::FAILURE
                }
            };
        }
        Ok(cmd @ (Parsed::ResetPassword(..) | Parsed::PasskeyPasswords(_))) => {
            return match passwords(cmd) {
                Ok(text) => {
                    print!("{text}");
                    ExitCode::SUCCESS
                }
                Err(msg) => {
                    eprintln!("emerald: {msg}");
                    ExitCode::FAILURE
                }
            };
        }
        Ok(Parsed::ImportPlex(data, opts)) => {
            return match import_plex(data.as_deref(), opts) {
                Ok(()) => ExitCode::SUCCESS,
                Err(msg) => {
                    eprintln!("emerald: {msg}");
                    ExitCode::FAILURE
                }
            };
        }
        Err(msg) => {
            eprintln!("emerald: {msg}");
            return ExitCode::from(2);
        }
    };
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("\nemerald: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn busy(data: Option<&Path>, idle: Duration) -> Result<&'static str, String> {
    let data = env_setup::data_dir(data)?;
    if gateway::activity::playing(&data.join("server.db").to_string_lossy(), idle) {
        return Ok("busy playback");
    }
    let iptv_db = data.join("iptv.db");
    let recording = tokio::runtime::Runtime::new()
        .map_err(|e| e.to_string())?
        .block_on(iptv::dvr::recording_soon(&iptv_db.to_string_lossy()))
        .map_err(|e| e.to_string())?;
    Ok(if recording { "busy recording" } else { "idle" })
}

/// The two password commands; both write to server.db and return their text.
fn passwords(cmd: Parsed) -> Result<String, String> {
    let (data, name) = match cmd {
        Parsed::ResetPassword(data, name) => (data, Some(name)),
        Parsed::PasskeyPasswords(data) => (data, None),
        _ => unreachable!("main passes only these two"),
    };
    let db = env_setup::data_dir(data.as_deref())?.join("server.db");
    let db = db.to_string_lossy();
    tokio::runtime::Runtime::new()
        .map_err(|e| e.to_string())?
        .block_on(async {
            match name {
                Some(name) => gateway::recovery::reset_password(&db, name.as_deref()).await,
                None => gateway::recovery::passkey_passwords(&db).await,
            }
        })
}

fn import_plex(data: Option<&Path>, mut opts: gateway::plex_import::Options) -> Result<(), String> {
    let data = env_setup::data_dir(data)?;
    let path = |key: &str, name: &str| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map_or_else(|| data.join(name), PathBuf::from)
    };
    let paths = gateway::plex_import::Paths {
        server_db: path("SERVER_DB_PATH", "server.db"),
        media_db: path("MEDIA_DB_PATH", "media.db"),
        backups: path("DB_BACKUP_DIR", "backups"),
    };
    opts.path = opts.path.map(|p| env_setup::expand_home(&p));
    tokio::runtime::Runtime::new()
        .map_err(|e| e.to_string())?
        .block_on(gateway::plex_import::run_cli(&paths, &opts))
}

/// Everything up to the runtime is single-threaded on purpose: it writes the
/// process environment the services read their configuration from.
fn run(args: Args) -> Result<(), String> {
    let data = env_setup::data_dir(args.data.as_deref())?;
    let media = media_folders(&args.media, &data)?;
    let tools = tools::discover()?;

    let port = match args.port {
        Some(p) => p,
        None => port_from_env()?,
    };

    // The public listener first, so a taken port is reported before anything
    // is written; then one loopback port per internal service.
    let public = bind(SocketAddr::new(args.bind, port)).map_err(|e| {
        format!(
            "cannot listen on {}:{port}: {e}\n  Another program (or another emerald) is using \
             that port. Start with a different one: emerald --port 3002",
            args.bind
        )
    })?;
    let loopback = || {
        bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .map_err(|e| format!("cannot open a loopback port: {e}"))
    };
    let (media_core, transcoder, iptv, recommender) =
        (loopback()?, loopback()?, loopback()?, loopback()?);
    let url_of = |l: &std::net::TcpListener| -> Result<String, String> {
        let addr = l.local_addr().map_err(|e| e.to_string())?;
        Ok(format!("http://{addr}"))
    };

    let web = spa::unpack(&data.join("web"))
        .map_err(|e| format!("cannot unpack the web app into {}: {e}", data.display()))?;

    // SAFETY (for every set_var below): no other thread exists yet.
    env_setup::apply(&env_setup::Wiring {
        data: &data,
        media: &media,
        web: &web,
        port,
        media_core_url: url_of(&media_core)?,
        transcoder_url: url_of(&transcoder)?,
        iptv_url: url_of(&iptv)?,
        recommender_url: url_of(&recommender)?,
        tools: &tools,
        verbose: args.verbose,
    })?;

    println!("The Emerald Exchange {}", env!("CARGO_PKG_VERSION"));
    println!("  media   {}", display_list(&media));
    println!("  data    {}", data.display());
    println!("  ffmpeg  {}", tools.describe());
    if !spa::bundled() {
        println!(
            "  web app NOT bundled in this build (run `npm run build` before `cargo build -p \
             emerald`); the API is served, the page is a placeholder"
        );
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the async runtime: {e}"))?;
    runtime.block_on(serve_all(Listeners {
        public,
        media_core,
        transcoder,
        iptv,
        recommender,
    }))
}

fn bind(addr: SocketAddr) -> std::io::Result<std::net::TcpListener> {
    let listener = std::net::TcpListener::bind(addr)?;
    // tokio adopts it later; it must be non-blocking by then.
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn display_list(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The media folders: `--media`, else EMERALD_MEDIA, else what an earlier
/// start saved, else a prompt on a terminal. The answer is saved so the next
/// start needs no argument.
fn media_folders(from_args: &[PathBuf], data: &Path) -> Result<Vec<PathBuf>, String> {
    let saved_at = data.join("emerald.conf");
    let mut chosen: Vec<PathBuf> = from_args.to_vec();
    if chosen.is_empty()
        && let Some(raw) = std::env::var_os("EMERALD_MEDIA")
    {
        chosen = std::env::split_paths(&raw)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
    }
    let mut fresh = !chosen.is_empty();
    if chosen.is_empty() {
        chosen = env_setup::read_saved_media(&saved_at);
    }
    if chosen.is_empty() {
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            return Err(
                "no media folder given.\n  Start with: emerald --media /path/to/your/media\n  \
                 (the folder that holds your movies and shows; it is only read, never changed)"
                    .into(),
            );
        }
        chosen = vec![prompt_for_media()?];
        fresh = true;
    }

    let mut folders = Vec::new();
    for path in chosen {
        let path = env_setup::expand_home(&path);
        let abs = std::path::absolute(&path)
            .map_err(|e| format!("media folder {}: {e}", path.display()))?;
        if !abs.is_dir() {
            return Err(format!(
                "media folder {} does not exist (or is not a folder).",
                abs.display()
            ));
        }
        if !folders.contains(&abs) {
            folders.push(abs);
        }
    }
    if fresh {
        env_setup::save_media(&saved_at, &folders)
            .map_err(|e| format!("cannot write {}: {e}", saved_at.display()))?;
    }
    Ok(folders)
}

fn prompt_for_media() -> Result<PathBuf, String> {
    loop {
        print!("Folder that holds your movies and shows: ");
        std::io::stdout().flush().map_err(|e| e.to_string())?;
        let mut line = String::new();
        let read = std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if read == 0 {
            return Err("no media folder given.".into());
        }
        // A path dragged into a terminal often arrives quoted.
        let answer = line.trim().trim_matches(['"', '\'']).trim();
        if answer.is_empty() {
            continue;
        }
        let path = env_setup::expand_home(Path::new(answer));
        if path.is_dir() {
            return Ok(path);
        }
        println!("  {} is not a folder; try again.", path.display());
    }
}

struct Listeners {
    public: std::net::TcpListener,
    media_core: std::net::TcpListener,
    transcoder: std::net::TcpListener,
    iptv: std::net::TcpListener,
    recommender: std::net::TcpListener,
}

type ServiceResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn serve_all(listeners: Listeners) -> Result<(), String> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let adopt = |l: std::net::TcpListener| {
        tokio::net::TcpListener::from_std(l).map_err(|e| format!("cannot adopt a listener: {e}"))
    };
    let public = adopt(listeners.public)?;
    let public_addr = public.local_addr().map_err(|e| e.to_string())?;

    // One stop signal, fanned out to every service's graceful shutdown.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let stopped = move || {
        let mut rx = stop_rx.clone();
        async move {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
    };

    let mut services = tokio::task::JoinSet::<(&'static str, ServiceResult)>::new();
    {
        let (l, stop) = (adopt(listeners.media_core)?, stopped());
        services
            .spawn(async move { ("media-core", media_core::serve::serve(Some(l), stop).await) });
        let (l, stop) = (adopt(listeners.transcoder)?, stopped());
        services
            .spawn(async move { ("transcoder", transcoder::serve::serve(Some(l), stop).await) });
        let (l, stop) = (adopt(listeners.iptv)?, stopped());
        services.spawn(async move { ("iptv", iptv::serve::serve(Some(l), stop).await) });
        let (l, stop) = (adopt(listeners.recommender)?, stopped());
        services.spawn(async move {
            (
                "recommender",
                recommender::serve::serve(Some(l), stop).await,
            )
        });
        let opts = gateway::serve::Options {
            listener: Some(public),
            ffmpeg_optional: true,
        };
        let stop = stopped();
        services.spawn(async move { ("gateway", gateway::serve::serve(opts, stop).await) });
    }

    let announce = tokio::spawn(announce_when_ready(public_addr));

    // Run until a stop signal, or until any service ends (none should).
    let mut failure: Option<String> = None;
    tokio::select! {
        () = shutdown_signal() => println!("\nStopping..."),
        ended = services.join_next() => {
            failure = Some(match ended {
                Some(Ok((name, Ok(())))) => format!("{name} stopped unexpectedly"),
                Some(Ok((name, Err(e)))) => format!("{name} failed to start: {e}"),
                Some(Err(e)) => format!("a service crashed: {e}"),
                None => "no service is running".into(),
            });
        }
    }
    announce.abort();
    let _ = stop_tx.send(true);
    let drain = async {
        while let Some(ended) = services.join_next().await {
            if let Ok((name, Err(e))) = ended {
                tracing::warn!("{name} ended with an error: {e}");
            }
        }
    };
    if tokio::time::timeout(SHUTDOWN_GRACE, drain).await.is_err() {
        eprintln!("emerald: services did not stop within {SHUTDOWN_GRACE:?}; exiting anyway");
    }
    match failure {
        Some(msg) => Err(msg),
        None => {
            println!("Stopped.");
            Ok(())
        }
    }
}

/// Print the address once the gateway answers its health check.
async fn announce_when_ready(public: SocketAddr) {
    let probe = SocketAddr::new(
        if public.ip().is_unspecified() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            public.ip()
        },
        public.port(),
    );
    let started = std::time::Instant::now();
    loop {
        if health_ok(probe).await {
            break;
        }
        if started.elapsed() > Duration::from_secs(120) {
            eprintln!("emerald: the server has not answered its health check after 2 minutes");
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("\nReady. Open:");
    println!("    http://localhost:{}", public.port());
    if public.ip().is_unspecified()
        && let Some(lan) = tools::lan_address()
    {
        println!(
            "    http://{lan}:{}   (other devices on your network)",
            public.port()
        );
    }
    println!("\nYour library is being scanned now; titles appear as they are found.");
    println!("Press Ctrl+C to stop.");
}

/// A dependency-free `GET /api/health`: true on a 200.
async fn health_ok(addr: SocketAddr) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let attempt = async {
        let mut stream = tokio::net::TcpStream::connect(addr).await.ok()?;
        stream
            .write_all(b"GET /api/health HTTP/1.0\r\nHost: localhost\r\n\r\n")
            .await
            .ok()?;
        let mut head = [0u8; 32];
        let n = stream.read(&mut head).await.ok()?;
        Some(head[..n].starts_with(b"HTTP/1.0 200") || head[..n].starts_with(b"HTTP/1.1 200"))
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(2), attempt).await,
        Ok(Some(true))
    )
}

/// Ctrl+C everywhere; SIGTERM too on unix (systemd, docker stop).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => tokio::select! {
                () = ctrl_c => {},
                _ = term.recv() => {},
            },
            Err(_) => ctrl_c.await,
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Parsed, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_both_flag_forms_and_repeated_media() {
        let Ok(Parsed::Run(a)) = parse(&[
            "--media",
            "/a",
            "--media=/b",
            "--port=4000",
            "--bind",
            "127.0.0.1",
            "--data=/d",
        ]) else {
            panic!("expected Run");
        };
        assert_eq!(a.media, vec![PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(a.port, Some(4000));
        assert_eq!(a.bind, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(a.data, Some(PathBuf::from("/d")));
    }

    #[test]
    fn busy_takes_an_optional_number_of_seconds() {
        assert!(matches!(parse(&["--busy"]), Ok(Parsed::Busy(None, d)) if d.as_secs() == 600));
        assert!(matches!(parse(&["--busy", "5"]), Ok(Parsed::Busy(None, d)) if d.as_secs() == 5));
        assert!(parse(&["--busy=soon"]).is_err());
    }

    #[test]
    fn rejects_bad_input_with_a_readable_message() {
        assert!(parse(&["--port", "0"]).is_err());
        assert!(parse(&["--port", "http"]).is_err());
        assert!(parse(&["--media"]).err().unwrap().contains("needs a value"));
        assert!(
            parse(&["--nope"])
                .err()
                .unwrap()
                .contains("unknown argument")
        );
        let Ok(Parsed::Print(help)) = parse(&["--help"]) else {
            panic!("expected Print");
        };
        assert!(help.contains("--import-plex [PATH]") && !help.contains("{IMPORT}"));
    }
    #[test]
    fn import_plex_takes_an_optional_path_and_its_own_flags() {
        let Ok(Parsed::ImportPlex(data, o)) = parse(&[
            "--import-plex",
            "/plex",
            "--plex-user",
            "Kim=kim",
            "--plex-user=Sam=none",
            "--yes",
            "--data",
            "/d",
        ]) else {
            panic!("expected ImportPlex");
        };
        assert_eq!(data, Some(PathBuf::from("/d")));
        assert_eq!(o.path, Some(PathBuf::from("/plex")));
        assert_eq!(o.users, ["Kim=kim", "Sam=none"]);
        assert!(o.yes && !o.dry_run);
        let Ok(Parsed::ImportPlex(_, o)) = parse(&["--import-plex", "--dry-run"]) else {
            panic!("expected ImportPlex");
        };
        assert_eq!((o.path, o.dry_run), (None, true));
        // Alone they would silently start a server.
        assert!(parse(&["--dry-run"]).is_err());
    }
}
