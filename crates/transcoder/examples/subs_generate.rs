//! Run subtitle generation on one file and print the result as JSON.
//!
//! ```text
//! TRANSCODER_WHISPER_BIN=… TRANSCODER_WHISPER_MODEL=… \
//!   cargo run --release -p transcoder --example subs_generate -- \
//!   <input> <resume-dir> [language] [audio-stream-index]
//! ```
//!
//! Used to measure accuracy and speed against reference transcripts; not part
//! of the service.

use std::path::Path;

use transcoder::subs::generate::{GenTools, generate};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: subs_generate <input> <resume-dir> [language] [audio-index]");
        std::process::exit(2);
    }
    let ffmpeg = std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".into());
    let tools = match GenTools::from_env(&ffmpeg) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let language = args.get(3).map(String::as_str).filter(|l| *l != "auto");
    let audio_index = args.get(4).and_then(|a| a.parse().ok());
    let result = generate(
        &tools,
        Path::new(&args[1]),
        audio_index,
        language,
        Path::new(&args[2]),
        |p| eprintln!("progress {:.1}%", p * 100.0),
    )
    .await;
    match result {
        Ok(g) => println!(
            "{}",
            serde_json::json!({
                "language": g.language,
                "audio_index": g.audio_index,
                "audio_seconds": g.audio_seconds,
                "wall_seconds": g.wall_seconds,
                "fresh_audio_seconds": g.fresh_audio_seconds,
                "cues": g.cues,
            })
        ),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
