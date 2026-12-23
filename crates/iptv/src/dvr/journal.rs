//! What a recording has on disk: numbered part files and an append-only
//! journal, both in `<DVR_DIR>/<id>/`.
//!
//! Every ffmpeg attempt writes its own `part-NNNN.ts`, numbered after the
//! highest part already in the directory, so nothing captured is ever
//! reopened, truncated or overwritten. The journal (`journal.jsonl`, one JSON
//! object per line, fsync'd per line) says when each part started, when its
//! first byte arrived, and how and when it ended; that is where the wall-clock
//! intervals and the gap reasons come from.
//!
//! The part files are the truth. A journal that is missing, cut mid-line or
//! full of garbage costs only timing detail: every part still plays, its
//! interval falling back to the file's own timestamps.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

pub const JOURNAL: &str = "journal.jsonl";
pub const MANIFEST: &str = "manifest.json";
/// MPEG-TS packet size; a killed ffmpeg can leave a torn last packet.
pub const TS_PACKET: u64 = 188;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "e", rename_all = "snake_case")]
pub enum Event {
    /// ffmpeg spawned for `part`. `offset`: the recording's share of the part
    /// file starts this many bytes in (a capture handed over from the
    /// recording before it on the channel; the file is shared by hard link).
    Start {
        part: u32,
        at: i64,
        pid: u32,
        #[serde(default, skip_serializing_if = "is_zero")]
        offset: u64,
    },
    /// The part's first byte reached the disk.
    Data { part: u32, at: i64 },
    /// The part is closed. `last` is when it last grew.
    End {
        part: u32,
        at: i64,
        last: i64,
        bytes: u64,
        reason: String,
        /// The recording's share of the part file ends here, though the file
        /// goes on growing (the capture was handed to the next recording).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u64>,
    },
    /// The recording was finalized.
    Final { at: i64 },
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The byte range of each part that belongs to the recording: `(offset,
/// limit)` from the journal, for parts shared with a neighbouring recording.
/// A part the journal does not mention is the recording's from end to end.
pub fn shares(events: &[Event]) -> std::collections::HashMap<u32, (u64, Option<u64>)> {
    let mut out = std::collections::HashMap::new();
    for e in events {
        match e {
            Event::Start { part, offset, .. } if *offset > 0 => {
                out.entry(*part).or_insert((0, None)).0 = *offset;
            }
            Event::End {
                part,
                limit: Some(limit),
                ..
            } => out.entry(*part).or_insert((0, None)).1 = Some(*limit),
            _ => {}
        }
    }
    out
}

/// The recording's playable share of a part: `(offset, length)`. All of the
/// file unless the journal says otherwise, minus a torn trailing TS packet.
pub fn share(
    part: &PartFile,
    shares: &std::collections::HashMap<u32, (u64, Option<u64>)>,
) -> (u64, u64) {
    let whole = playable_len(part);
    let (offset, limit) = shares.get(&part.n).copied().unwrap_or((0, None));
    let end = limit.map_or(whole, |l| l.min(whole));
    let offset = offset.min(end);
    (offset, end - offset)
}

pub fn part_name(n: u32) -> String {
    format!("part-{n:04}.ts")
}

fn part_number(name: &str) -> Option<u32> {
    name.strip_prefix("part-")?
        .strip_suffix(".ts")?
        .parse()
        .ok()
}

#[derive(Clone, Debug, PartialEq)]
pub struct PartFile {
    pub n: u32,
    pub path: PathBuf,
    pub bytes: u64,
    pub modified_ms: i64,
    pub created_ms: i64,
}

fn millis(t: std::io::Result<std::time::SystemTime>) -> Option<i64> {
    t.ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as i64)
}

/// The part files in `dir`, by number. A missing directory is no parts.
pub fn list_parts(dir: &Path) -> Vec<PartFile> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut parts: Vec<PartFile> = rd
        .flatten()
        .filter_map(|e| {
            let n = part_number(e.file_name().to_str()?)?;
            let m = e.metadata().ok().filter(|m| m.is_file())?;
            let modified_ms = millis(m.modified()).unwrap_or(0);
            Some(PartFile {
                n,
                path: e.path(),
                bytes: m.len(),
                modified_ms,
                created_ms: millis(m.created()).unwrap_or(modified_ms),
            })
        })
        .collect();
    parts.sort_by_key(|p| p.n);
    parts
}

/// The number for a new part: one past the highest on disk, so an existing
/// part is never chosen whatever the journal says.
pub fn next_part(dir: &Path) -> u32 {
    list_parts(dir).last().map_or(1, |p| p.n + 1)
}

/// fsync a directory, so a file just created or renamed in it survives a crash.
pub fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// The append side of a journal.
pub struct Journal {
    file: File,
}

impl Journal {
    /// Create the recording's directory and open its journal for appending.
    /// A journal whose last line was cut off (a crash mid-write) gets a
    /// newline first, so the torn line cannot swallow the next record.
    pub fn open(dir: &Path) -> std::io::Result<Journal> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(JOURNAL);
        let existed = path.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)?;
        if !existed {
            sync_dir(dir);
            if let Some(parent) = dir.parent() {
                sync_dir(parent);
            }
        } else if file.metadata()?.len() > 0 {
            let mut last = [0u8; 1];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                file.write_all(b"\n")?;
            }
        }
        Ok(Journal { file })
    }

    /// One line, one write, then fsync: the record is durable when this
    /// returns.
    pub fn append(&mut self, event: &Event) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(event).expect("journal event serializes");
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_data()
    }
}

/// Every record that parses. Torn or foreign lines are skipped.
pub fn read(dir: &Path) -> Vec<Event> {
    let Ok(bytes) = std::fs::read(dir.join(JOURNAL)) else {
        return Vec::new();
    };
    bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect()
}

/// The part ffmpeg was last started on and never closed in the journal: the
/// process (or the host) died under it.
pub fn open_part(events: &[Event]) -> Option<u32> {
    let part = events.iter().rev().find_map(|e| match e {
        Event::Start { part, .. } => Some(*part),
        _ => None,
    })?;
    let closed = events
        .iter()
        .any(|e| matches!(e, Event::End { part: p, .. } if *p == part));
    (!closed).then_some(part)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Interval {
    pub part: u32,
    /// Wall clock, ms since the epoch.
    pub start: i64,
    pub stop: i64,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Gap {
    pub start: i64,
    pub stop: i64,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    pub parts: Vec<Interval>,
    pub gaps: Vec<Gap>,
    pub captured_secs: f64,
    pub gap_secs: f64,
    pub bytes: u64,
}

/// A gap this short is the handover between two parts, not lost air time
/// worth a line of its own. It still counts in `gap_secs`.
const MIN_GAP_MS: i64 = 1;
/// How much stream the first write of a part already holds: ffmpeg's input
/// analysis (five seconds of a provider feed at most, two of a tuner's).
pub const FIRST_WRITE_LAG_MS: i64 = 5_000;

/// What was captured and what was not, over the programme `window`
/// (`[start, stop)`, cut at `now` while the programme is still on).
///
/// A part's interval runs from its first byte to its last growth (the
/// journal's `Data` and `End`); a part the journal does not describe, or never
/// closed, uses the file's creation and modification times. Gaps are the
/// window minus the union of the intervals; each takes the reason the part
/// before it ended (`not_started` before the first, `interrupted` when that
/// part was never closed: the process or host died).
pub fn coverage(events: &[Event], parts: &[PartFile], window: (i64, i64), now: i64) -> Coverage {
    let mut cov = Coverage::default();
    // (stop, reason) of each part that held data, to explain the gap after it.
    let mut ends: Vec<(i64, String)> = Vec::new();
    let shares = shares(events);
    for p in parts.iter().filter(|p| p.bytes > 0) {
        // Bytes that are this recording's: a shared part counts its share.
        let bytes = match shares.get(&p.n) {
            Some((offset, limit)) => limit
                .unwrap_or(p.bytes)
                .min(p.bytes)
                .saturating_sub(*offset),
            None => p.bytes,
        };
        let (mut started, mut data, mut end) = (None, None, None);
        for e in events {
            match e {
                Event::Start { part, at, .. } if *part == p.n => started = Some(*at),
                Event::Data { part, at } if *part == p.n => data = Some(*at),
                Event::End {
                    part, last, reason, ..
                } if *part == p.n => end = Some((*last, reason.clone())),
                _ => {}
            }
        }
        // The first write holds what ffmpeg read while it analysed the
        // input, so the part covers air time from that much before it, but
        // not from before ffmpeg was started.
        let start = match (data, started) {
            (Some(d), Some(s)) => (d - FIRST_WRITE_LAG_MS).max(s),
            (Some(d), None) => d - FIRST_WRITE_LAG_MS,
            (None, Some(s)) => s,
            (None, None) => p.created_ms.min(p.modified_ms),
        };
        let (stop, reason) = match end {
            Some((last, reason)) => (last, reason),
            None => (p.modified_ms, "interrupted".to_string()),
        };
        let stop = stop.max(start);
        cov.bytes += bytes;
        cov.parts.push(Interval {
            part: p.n,
            start,
            stop,
            bytes,
        });
        ends.push((stop, reason));
    }
    // A failed attempt that wrote nothing still explains the gap it sits in.
    for e in events {
        if let Event::End {
            part,
            at,
            bytes: 0,
            reason,
            ..
        } = e
            && !cov.parts.iter().any(|i| i.part == *part)
        {
            ends.push((*at, reason.clone()));
        }
    }
    ends.sort_by_key(|e| e.0);

    // The union of the intervals, for the captured total and the gaps.
    let mut spans: Vec<(i64, i64)> = cov.parts.iter().map(|i| (i.start, i.stop)).collect();
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (s, e) in spans {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    cov.captured_secs = merged.iter().map(|(s, e)| e - s).sum::<i64>() as f64 / 1000.0;

    let (from, until) = (window.0, window.1.min(now));
    let mut cursor = from;
    let push = |cov: &mut Coverage, start: i64, stop: i64| {
        if stop - start < MIN_GAP_MS {
            return;
        }
        // What ended just before the gap, else the first attempt that failed
        // inside it.
        let reason = ends
            .iter()
            .rev()
            .find(|(at, _)| *at <= start)
            .or_else(|| ends.iter().find(|(at, _)| *at < stop))
            .map_or_else(|| "not_started".to_string(), |(_, r)| r.clone());
        cov.gap_secs += (stop - start) as f64 / 1000.0;
        cov.gaps.push(Gap {
            start,
            stop,
            reason,
        });
    };
    for (s, e) in &merged {
        if *e <= cursor {
            continue;
        }
        if *s >= until {
            break;
        }
        if *s > cursor {
            push(&mut cov, cursor, *s);
        }
        cursor = cursor.max(*e);
    }
    if cursor < until {
        push(&mut cov, cursor, until);
    }
    cov
}

/// How many bytes of a part to play: all of it, minus a torn trailing packet
/// when it is MPEG-TS (starts on a sync byte), so the next part starts on a
/// packet boundary too.
pub fn playable_len(part: &PartFile) -> u64 {
    if part.bytes < TS_PACKET {
        // Not even one packet: nothing a player can use, unless it is not TS.
        return match first_byte(&part.path) {
            Some(0x47) => 0,
            _ => part.bytes,
        };
    }
    match first_byte(&part.path) {
        Some(0x47) => part.bytes - part.bytes % TS_PACKET,
        _ => part.bytes,
    }
}

fn first_byte(path: &Path) -> Option<u8> {
    let mut b = [0u8; 1];
    File::open(path).ok()?.read_exact(&mut b).ok()?;
    Some(b[0])
}

/// Write `bytes` to `dir/name` so a crash leaves the old file or the new one,
/// never a torn one: temp file, fsync, rename, fsync the directory.
pub fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let mut f = File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, dir.join(name))?;
    sync_dir(dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(dir: &Path, n: u32, bytes: &[u8]) -> PartFile {
        let path = dir.join(part_name(n));
        std::fs::write(&path, bytes).unwrap();
        list_parts(dir).into_iter().find(|p| p.n == n).unwrap()
    }

    #[test]
    fn parts_are_numbered_past_whatever_is_on_disk() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(next_part(d.path()), 1);
        assert_eq!(next_part(&d.path().join("missing")), 1);
        part(d.path(), 1, b"a");
        part(d.path(), 7, b"b");
        std::fs::write(d.path().join("part-x.ts"), b"").unwrap();
        std::fs::write(d.path().join("other.ts"), b"").unwrap();
        std::fs::create_dir(d.path().join("part-0009.ts")).unwrap();
        assert_eq!(
            list_parts(d.path()).iter().map(|p| p.n).collect::<Vec<_>>(),
            [1, 7]
        );
        assert_eq!(next_part(d.path()), 8);
        assert_eq!(part_name(8), "part-0008.ts");
        assert_eq!(part_number("part-12345.ts"), Some(12345));
    }

    #[test]
    fn the_journal_round_trips_and_survives_a_torn_or_garbage_line() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("rec");
        let start = Event::Start {
            part: 1,
            at: 10,
            pid: 5,
            offset: 0,
        };
        let end = Event::End {
            part: 1,
            at: 50,
            last: 40,
            bytes: 3,
            reason: "stall".into(),
            limit: None,
        };
        let mut j = Journal::open(&dir).unwrap();
        j.append(&start).unwrap();
        drop(j);
        // A crash mid-append leaves half a line with no newline.
        let path = dir.join(JOURNAL);
        let mut raw = std::fs::read(&path).unwrap();
        raw.extend_from_slice(b"{\"e\":\"data\",\"part\":1,\"a");
        std::fs::write(&path, &raw).unwrap();
        assert_eq!(read(&dir), std::slice::from_ref(&start));
        assert_eq!(open_part(&read(&dir)), Some(1));
        // Reopening repairs the tail, so the next record is its own line.
        let mut j = Journal::open(&dir).unwrap();
        j.append(&end).unwrap();
        assert_eq!(read(&dir), [start.clone(), end.clone()]);
        assert_eq!(open_part(&read(&dir)), None);
        // Garbage, binary and an unknown record type are skipped.
        let mut raw = std::fs::read(&path).unwrap();
        raw.splice(
            0..0,
            b"\xff\xfe\x00junk\n{\"e\":\"future\",\"x\":1}\n[]\n\n"
                .iter()
                .copied(),
        );
        std::fs::write(&path, &raw).unwrap();
        assert_eq!(read(&dir), [start, end]);
        // No journal at all.
        std::fs::remove_file(&path).unwrap();
        assert!(read(&dir).is_empty());
        assert_eq!(open_part(&[]), None);
    }

    #[test]
    fn coverage_lists_intervals_and_explains_each_gap() {
        let d = tempfile::tempdir().unwrap();
        let p1 = part(d.path(), 1, &[1; 100]);
        let p2 = part(d.path(), 2, &[1; 50]);
        let events = [
            Event::Start {
                part: 1,
                at: 1_000,
                pid: 1,
                offset: 0,
            },
            Event::Data { part: 1, at: 2_000 },
            Event::End {
                part: 1,
                at: 11_000,
                last: 10_000,
                bytes: 100,
                reason: "stall".into(),
                limit: None,
            },
            Event::Start {
                part: 2,
                at: 12_000,
                pid: 2,
                offset: 0,
            },
            Event::Data {
                part: 2,
                at: 14_000,
            },
            Event::End {
                part: 2,
                at: 20_000,
                last: 20_000,
                bytes: 50,
                reason: "stop".into(),
                limit: None,
            },
        ];
        let cov = coverage(&events, &[p1.clone(), p2.clone()], (0, 30_000), 60_000);
        assert_eq!(
            cov.parts,
            [
                // First byte at 2 s: on air from 1 s (the spawn), not before.
                Interval {
                    part: 1,
                    start: 1_000,
                    stop: 10_000,
                    bytes: 100
                },
                // First byte at 14 s: the 2 s ffmpeg held before writing.
                Interval {
                    part: 2,
                    start: 12_000,
                    stop: 20_000,
                    bytes: 50
                },
            ]
        );
        let gaps: Vec<(i64, i64, &str)> = cov
            .gaps
            .iter()
            .map(|g| (g.start, g.stop, g.reason.as_str()))
            .collect();
        assert_eq!(
            gaps,
            [
                (0, 1_000, "not_started"),
                (10_000, 12_000, "stall"),
                (20_000, 30_000, "stop"),
            ]
        );
        assert_eq!(
            (cov.captured_secs, cov.gap_secs, cov.bytes),
            (17.0, 13.0, 150)
        );
        // While the programme is on, the window ends at `now`.
        let live = coverage(&events, &[p1.clone(), p2.clone()], (0, 30_000), 20_000);
        assert_eq!(live.gaps.len(), 2);
        // Time captured outside the programme window (padding) is no gap.
        let padded = coverage(&events, &[p1, p2], (5_000, 9_000), 60_000);
        assert!(padded.gaps.is_empty());
        assert_eq!(padded.captured_secs, 17.0);
    }

    #[test]
    fn coverage_without_a_journal_falls_back_to_the_files() {
        let d = tempfile::tempdir().unwrap();
        let p1 = part(d.path(), 1, &[1; 10]);
        let empty = part(d.path(), 2, b"");
        let cov = coverage(
            &[],
            &[p1.clone(), empty],
            (0, p1.modified_ms + 5_000),
            i64::MAX,
        );
        assert_eq!(cov.parts.len(), 1, "an empty part is no interval");
        assert_eq!(cov.bytes, 10);
        assert!(cov.parts[0].start <= cov.parts[0].stop);
        assert_eq!(cov.parts[0].stop, p1.modified_ms);
        // Never closed in the journal: the process died under it.
        assert_eq!(cov.gaps.last().unwrap().reason, "interrupted");
        // A part with a Start but no End ends at its file's mtime.
        let started = [Event::Start {
            part: 1,
            at: p1.modified_ms - 3_000,
            pid: 1,
            offset: 0,
        }];
        let cov = coverage(&started, std::slice::from_ref(&p1), (0, 1), i64::MAX);
        assert_eq!(cov.captured_secs, 3.0);
        // A failed attempt with no bytes still names the reason for its gap.
        let failed = [Event::End {
            part: 3,
            at: 500,
            last: 500,
            bytes: 0,
            reason: "exit code=1".into(),
            limit: None,
        }];
        let cov = coverage(&failed, &[], (0, 1_000), i64::MAX);
        assert_eq!(cov.gaps.len(), 1);
        assert_eq!((cov.gaps[0].start, cov.gaps[0].stop), (0, 1_000));
        assert_eq!(cov.gaps[0].reason, "exit code=1");
        assert_eq!(cov.gap_secs, 1.0);
    }

    #[test]
    fn a_torn_trailing_ts_packet_is_not_played() {
        let d = tempfile::tempdir().unwrap();
        let mut ts = vec![0u8; 188 * 3 + 50];
        ts[0] = 0x47;
        assert_eq!(playable_len(&part(d.path(), 1, &ts)), 188 * 3);
        assert_eq!(playable_len(&part(d.path(), 2, &ts[..188 * 2])), 188 * 2);
        assert_eq!(playable_len(&part(d.path(), 3, &ts[..100])), 0);
        // Not MPEG-TS: served whole.
        assert_eq!(playable_len(&part(d.path(), 4, &[1u8; 200])), 200);
        assert_eq!(playable_len(&part(d.path(), 5, b"abc")), 3);
    }

    #[test]
    fn a_shared_part_counts_and_plays_only_the_recordings_share() {
        let d = tempfile::tempdir().unwrap();
        let mut ts = vec![0u8; 188 * 10];
        ts[0] = 0x47;
        let p = part(d.path(), 1, &ts);
        let start = |offset| Event::Start {
            part: 1,
            at: 0,
            pid: 1,
            offset,
        };
        let end = |limit| Event::End {
            part: 1,
            at: 9,
            last: 9,
            bytes: 188 * 6,
            reason: "handover to x".into(),
            limit,
        };
        // The recording that handed its capture on: up to the limit, though
        // the file kept growing.
        let first = [start(0), end(Some(188 * 6))];
        assert_eq!(share(&p, &shares(&first)), (0, 188 * 6));
        assert_eq!(
            coverage(&first, std::slice::from_ref(&p), (0, 1), 99).bytes,
            188 * 6
        );
        // The one that took it over: from its offset to the end of the file.
        let second = [start(188 * 4)];
        assert_eq!(share(&p, &shares(&second)), (188 * 4, 188 * 6));
        assert_eq!(
            coverage(&second, std::slice::from_ref(&p), (0, 1), 99).bytes,
            188 * 6
        );
        // Handed on again later: both ends.
        let middle = [start(188 * 4), end(Some(188 * 9))];
        assert_eq!(share(&p, &shares(&middle)), (188 * 4, 188 * 5));
        // Nonsense in the journal never reaches outside the file.
        let wild = [start(188 * 50), end(Some(188 * 99))];
        assert_eq!(share(&p, &shares(&wild)), (188 * 10, 0));
        // No journal: the whole file.
        assert_eq!(share(&p, &shares(&[])), (0, 188 * 10));
        // An old journal line without the new fields still reads.
        let old: Event = serde_json::from_str(r#"{"e":"start","part":1,"at":5,"pid":7}"#).unwrap();
        assert_eq!(
            old,
            Event::Start {
                part: 1,
                at: 5,
                pid: 7,
                offset: 0
            }
        );
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"e":"start","part":1,"at":5,"pid":7}"#
        );
    }

    #[test]
    fn write_atomic_replaces_and_leaves_no_temp() {
        let d = tempfile::tempdir().unwrap();
        write_atomic(d.path(), MANIFEST, b"one").unwrap();
        write_atomic(d.path(), MANIFEST, b"two").unwrap();
        assert_eq!(std::fs::read(d.path().join(MANIFEST)).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }
}
