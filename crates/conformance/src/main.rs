//! `emerald-conformance --base URL --token DEVICE_TOKEN [--level core]`

use std::process::ExitCode;

use emerald_conformance::{Contract, Verdict, check_core};

const HELP: &str = "\
emerald-conformance: does a server speak Emerald?

USAGE:
    emerald-conformance --base <URL> --token <DEVICE TOKEN> [--level core]

OPTIONS:
    --base <URL>      The address clients use, for example http://localhost:3001
    --token <TOKEN>   A device token of a member without a rating cap.
                      Also: EMERALD_TOKEN, which other users of this computer
                      cannot see in the process list.
    --level <LEVEL>   core (the default). Live and Agent have no checks yet.
    -h, --help        This text.

The checks save one second of progress on a movie the member has not started
and then forget it, ask to play that movie, and request two device codes that
nobody approves. Nothing else changes on the server.

EXIT CODE:
    0  conforms    1  a check failed    2  could not run    3  not proven
";

struct Args {
    base: String,
    token: String,
}

/// Ok(None): the help was asked for.
fn parse(
    mut argv: impl Iterator<Item = String>,
    env_token: Option<String>,
) -> Result<Option<Args>, String> {
    let (mut base, mut token) = (None, env_token.filter(|t| !t.trim().is_empty()));
    while let Some(arg) = argv.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg, None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| argv.next())
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag.as_str() {
            "-h" | "--help" => return Ok(None),
            "--base" => base = Some(value()?),
            "--token" => token = Some(value()?),
            "--level" => match value()?.to_lowercase().as_str() {
                "core" => {}
                "live" | "agent" => return Err("only level core has checks so far".into()),
                _ => return Err("--level must be core".into()),
            },
            // Not echoed: a mistyped flag can be a pasted token.
            _ => return Err("unknown argument (see --help)".into()),
        }
    }
    let base = base.ok_or("--base is missing (see --help)")?;
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err("--base must start with http:// or https://".into());
    }
    let token = token.ok_or("--token is missing (see --help)")?;
    Ok(Some(Args { base, token }))
}

fn run(args: &Args) -> Result<Verdict, String> {
    let version = Contract::load()?.version().to_string();
    println!("Emerald contract {version}, level Core: {}\n", args.base);
    let report = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(check_core(&args.base, &args.token))?;
    println!("{report}");
    Ok(report.verdict())
}

fn main() -> ExitCode {
    let done = parse(
        std::env::args().skip(1),
        std::env::var("EMERALD_TOKEN").ok(),
    )
    .and_then(|args| args.as_ref().map(run).transpose());
    match done {
        Ok(None) => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Ok(Some(Verdict::Conforms)) => ExitCode::SUCCESS,
        Ok(Some(Verdict::Fails)) => ExitCode::from(1),
        Ok(Some(Verdict::Unproven)) => ExitCode::from(3),
        Err(why) => {
            eprintln!("emerald-conformance: {why}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str, env: Option<&str>) -> Result<Option<(String, String)>, String> {
        let argv = line.split_whitespace().map(str::to_string);
        parse(argv, env.map(str::to_string)).map(|a| a.map(|a| (a.base, a.token)))
    }

    #[test]
    fn arguments() {
        let want = Ok(Some(("http://h".to_string(), "T".to_string())));
        assert_eq!(args("--base http://h --token T --level core", None), want);
        assert_eq!(args("--base=http://h --token=T", None), want);
        assert_eq!(args("--base http://h", Some("T")), want);
        assert_eq!(args("--help", None), Ok(None));
        for bad in [
            "",
            "--base http://h",
            "--token T",
            "--base h --token T",
            "--base http://h --token T --level live",
            "--base http://h --token",
        ] {
            assert!(args(bad, None).is_err(), "{bad}");
        }
        let typo = args("--tokn=hush", None).unwrap_err();
        assert!(!typo.contains("hush"));
    }
}
