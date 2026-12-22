//! `describer gaps|check|track`: see `--help`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use describer::check::{Rules, check};
use describer::script::{Name, Script};
use describer::timing::{GapRules, Speech, gaps, speech_spans};
use describer::{track, wav};

const HELP: &str = "describer: audio description for blind viewers

  describer gaps  SPEECH.json [--wpm N] [--guard-ms N] [--min-gap-ms N]
      Print the gaps between speech as JSON, each with a word budget.
  describer check SCRIPT.json SPEECH.json [NAMES.json] [--wpm N]
      Print every broken rule as JSON; exit 1 if there is any.
  describer track SCRIPT.json SPEECH.json FILM OUT.mp4 [--lang eng]
      Lay the voiced lines on one timeline (OUT.mp4.ad.wav) and print the
      ffmpeg arguments, one per line, that add it as a second audio track.

SPEECH.json comes from tools/transcribe.py; voiced clips from tools/voice.py.";

fn flag(args: &mut Vec<String>, name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    if i + 1 >= args.len() {
        return None;
    }
    args.remove(i);
    Some(args.remove(i))
}

fn load<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))
}

fn run() -> Result<bool, String> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let wpm = flag(&mut args, "--wpm").and_then(|v| v.parse().ok());
    let guard = flag(&mut args, "--guard-ms").and_then(|v| v.parse().ok());
    let min_gap = flag(&mut args, "--min-gap-ms").and_then(|v| v.parse().ok());
    let lang = flag(&mut args, "--lang").unwrap_or_else(|| "eng".into());
    let mut gap_rules = GapRules::default();
    let mut rules = Rules::default();
    if let Some(w) = wpm {
        gap_rules.voice_wpm = w;
        rules.voice_wpm = w;
    }
    if let Some(g) = guard {
        gap_rules.guard_ms = g;
    }
    if let Some(m) = min_gap {
        gap_rules.min_gap_ms = m;
    }
    let strs: Vec<&str> = args.iter().map(String::as_str).collect();
    match strs.as_slice() {
        ["gaps", speech] => {
            let speech: Speech = load(speech)?;
            let g = gaps(&speech_spans(&speech), speech.duration_ms, gap_rules);
            println!("{}", serde_json::to_string_pretty(&g).unwrap());
            Ok(true)
        }
        ["check", script, speech, rest @ ..] if rest.len() <= 1 => {
            let script: Script = load(script)?;
            let speech: Speech = load(speech)?;
            let names: Vec<Name> = match rest.first() {
                Some(p) => load(p)?,
                None => Vec::new(),
            };
            let v = check(
                &script,
                &speech_spans(&speech),
                speech.duration_ms,
                &names,
                rules,
            );
            println!("{}", serde_json::to_string_pretty(&v).unwrap());
            eprintln!("{} lines, {} broken rules", script.lines.len(), v.len());
            Ok(v.is_empty())
        }
        ["track", script_path, speech, film, out] => {
            let script: Script = load(script_path)?;
            let speech: Speech = load(speech)?;
            let base = Path::new(script_path).parent().unwrap_or(Path::new("."));
            let mut clips = Vec::new();
            for l in &script.lines {
                let rel = l
                    .audio
                    .as_ref()
                    .ok_or(format!("line {} has no voiced clip", l.id))?;
                let pcm = wav::read(&base.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
                clips.push((l.start_ms, pcm));
            }
            let rate = clips.first().map_or(22_050, |c| c.1.rate);
            let refs: Vec<(u64, &wav::Pcm)> = clips.iter().map(|(s, p)| (*s, p)).collect();
            let line = wav::timeline(rate, speech.duration_ms, &refs).map_err(|e| e.to_string())?;
            let wav_path = PathBuf::from(format!("{out}.ad.wav"));
            std::fs::write(&wav_path, wav::encode(&line)).map_err(|e| e.to_string())?;
            for a in track::mux_args(film, &wav_path.to_string_lossy(), out, &lang) {
                println!("{a}");
            }
            Ok(true)
        }
        _ => {
            eprintln!("{HELP}");
            Ok(false)
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("describer: {e}");
            ExitCode::from(2)
        }
    }
}
