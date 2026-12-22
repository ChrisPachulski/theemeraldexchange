//! Read one image subtitle stream into text and print the cues as JSON.
//!
//!   cargo run -p transcoder --release --example ocr_track -- \
//!       <file> <stream index> <codec> [language]
//!
//! Needs real `ffmpeg` and `tesseract` (`TRANSCODER_TESSERACT_BIN`, default
//! `tesseract`; `TRANSCODER_OCR_THREADS`, default 2). The measuring tool
//! behind the numbers quoted for `subs::ocr`; `OCR_CAP_HEIGHT`, `OCR_PADDING`,
//! `OCR_PSM` and `OCR_DPI` override the tuned defaults for experiments.

use std::path::Path;

use transcoder::subs::ocr::{OcrOptions, OcrTools, read_image_track_with};

fn env<T: std::str::FromStr>(key: &str) -> Option<T> {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: ocr_track <file> <stream index> <codec> [language]");
        std::process::exit(2);
    }
    let mut tools = OcrTools::from_env("ffmpeg");
    if tools.tesseract_bin.is_none() {
        tools.tesseract_bin = Some("tesseract".into());
    }
    let mut opts = OcrOptions::default();
    opts.cap_height = env("OCR_CAP_HEIGHT").unwrap_or(opts.cap_height);
    opts.padding = env("OCR_PADDING").unwrap_or(opts.padding);
    opts.psm = env("OCR_PSM").unwrap_or(opts.psm);
    opts.dpi = env("OCR_DPI").unwrap_or(opts.dpi);
    let index: i64 = args[1].parse().unwrap_or(0);
    let started = std::time::Instant::now();
    let result = read_image_track_with(
        &tools,
        Path::new(&args[0]),
        index,
        &args[2],
        args.get(3).map(String::as_str),
        &opts,
    )
    .await;
    match result {
        Ok(report) => {
            let json = serde_json::json!({
                "cues": report.cues,
                "pack": report.pack,
                "fallback": report.fallback,
                "pictures": report.pictures,
                "pages": report.pages,
                "mean_confidence": report.mean_confidence,
                "forced": report.forced,
                "wall_ms": started.elapsed().as_millis() as u64,
            });
            println!("{json}");
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
