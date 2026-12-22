//! Audio description for blind viewers.
//!
//! The model work (looking at frames and writing a line) happens outside this
//! crate. This crate is the part a computer can prove:
//!
//! * [`timing`]: where people speak, and the gaps a line may go in.
//! * [`script`]: the written lines, each with the frame that proves it.
//! * [`check`]: no line over speech, no two lines at once, no name the film
//!   itself has not given yet, a proving frame for every line.
//! * [`wav`] and [`track`]: lay the voiced lines on one timeline and build the
//!   ffmpeg call that adds it as a second audio track.
//!
//! Nothing here runs on the NAS or inside media-core or the transcoder: it is
//! a batch tool. It reuses their conventions (ffmpeg as a child process,
//! whisper for speech) rather than their processes.

pub mod check;
pub mod script;
pub mod timing;
pub mod track;
pub mod wav;
