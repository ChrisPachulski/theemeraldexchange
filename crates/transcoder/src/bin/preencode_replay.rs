//! The predictor grader as a program of its own. The code is in the library, and
//! the image has only the `transcoder` binary: there it answers to this name.

fn main() -> std::process::ExitCode {
    transcoder::preencode::replay_cli::main().into()
}
