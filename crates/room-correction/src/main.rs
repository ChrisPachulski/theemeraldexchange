use std::{
    fs::{self, File},
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use room_correction::{
    Capture, Layout, Measurement, Report, SAMPLE_RATE, Solution, analyze_capture, read_mono, solve,
    write_period,
};
use serde::Serialize;

const USAGE: &str = "usage:
  room-correction signal --layout 2.0|5.1|7.1 --out period.wav
  room-correction solve --layout 2.0|5.1|7.1 --captures DIR --out DIR";

type Error = Box<dyn std::error::Error>;

#[derive(Serialize)]
struct CaptureReport {
    seat: u32,
    spot: u32,
    #[serde(flatten)]
    capture: Capture,
}

#[derive(Serialize)]
struct FullReport<'a> {
    #[serde(flatten)]
    report: &'a Report,
    captures: &'a [CaptureReport],
}

#[derive(Serialize)]
struct FilterShape {
    shape: [usize; 3],
    rate: u32,
    latency_samples: usize,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("room-correction: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), Error> {
    let (command, options) = args.split_first().ok_or(USAGE)?;
    let layout: Layout = option(options, "--layout")?.parse()?;
    let out = PathBuf::from(option(options, "--out")?);
    match command.as_str() {
        "signal" => Ok(write_period(layout, BufWriter::new(File::create(out)?))?),
        "solve" => solve_dir(layout, Path::new(option(options, "--captures")?), &out),
        _ => Err(USAGE.into()),
    }
}

fn option<'a>(options: &'a [String], name: &str) -> Result<&'a str, Error> {
    options
        .chunks(2)
        .find_map(|pair| match pair {
            [key, value] if key == name => Some(value.as_str()),
            _ => None,
        })
        .ok_or_else(|| format!("missing {name}\n{USAGE}").into())
}

/// `seat<N>_spot<M>.wav` to `(N, M)`.
fn seat_and_spot(path: &Path) -> Option<(u32, u32)> {
    let name = path.file_name()?.to_str()?.strip_suffix(".wav")?;
    let (seat, spot) = name.strip_prefix("seat")?.split_once("_spot")?;
    Some((seat.parse().ok()?, spot.parse().ok()?))
}

fn solve_dir(layout: Layout, captures: &Path, out: &Path) -> Result<(), Error> {
    let mut files = Vec::new();
    for entry in fs::read_dir(captures)? {
        let path = entry?.path();
        if let Some(place) = seat_and_spot(&path) {
            files.push((place, path));
        }
    }
    files.sort();

    let mut reports = Vec::new();
    let mut measurements = Vec::new();
    for ((seat, spot), path) in files {
        let recording = read_mono(BufReader::new(File::open(&path)?))
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let mut capture = analyze_capture(layout, &recording);
        if let Some(problem) = capture.problem {
            eprintln!("seat {seat} spot {spot} left out: {problem:?}");
        }
        if let Some(responses) = capture.responses.take() {
            measurements.push(Measurement {
                seat,
                spot,
                responses,
            });
        }
        reports.push(CaptureReport {
            seat,
            spot,
            capture,
        });
    }

    let Solution { filters, report } = solve(layout, &measurements)?;
    fs::create_dir_all(out)?;
    let full = FullReport {
        report: &report,
        captures: &reports,
    };
    fs::write(out.join("report.json"), serde_json::to_vec_pretty(&full)?)?;
    let shape = FilterShape {
        shape: [filters.inputs, filters.outputs, filters.taps],
        rate: SAMPLE_RATE,
        latency_samples: filters.latency_samples,
    };
    fs::write(out.join("filters.json"), serde_json::to_vec_pretty(&shape)?)?;
    let mut data = BufWriter::new(File::create(out.join("filters.f32"))?);
    for tap in &filters.data {
        data.write_all(&tap.to_le_bytes())?;
    }
    data.flush()?;
    Ok(())
}
