//! Ground truth: what the tuner really did, for graders. Every connection's
//! life is cut into wall-clock intervals labelled with what was going out on
//! the socket, so a test can add up "minutes the signal carried" without
//! trusting the player under test.

use std::collections::HashMap;
use std::io::Write;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The channel's packets were going out in real time, untouched.
    Carried,
    /// Packets were going out with a packet_loss window open.
    Degraded,
    /// Nothing was sent though the socket was open (slow_lock, stall).
    Silent,
    /// The client read too slowly; what was due in this interval was discarded.
    Overrun,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Interval {
    pub conn: u64,
    /// Guide number.
    pub channel: String,
    /// "hdhr" or "xtream".
    pub via: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tuner: Option<usize>,
    pub state: State,
    /// The fault behind a state other than `carried`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub fault: Option<String>,
    pub start_unix_ms: u64,
    pub end_unix_ms: u64,
    pub packets_sent: u64,
    pub packets_dropped: u64,
}

impl Interval {
    pub fn millis(&self) -> u64 {
        self.end_unix_ms.saturating_sub(self.start_unix_ms)
    }
}

/// One line of the JSONL log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    TunerStart {
        unix_ms: u64,
        http_port: u16,
        stream_port: u16,
        tuner_count: usize,
        channels: Vec<String>,
    },
    Connect {
        unix_ms: u64,
        conn: u64,
        channel: String,
        via: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        tuner: Option<usize>,
        peer: String,
    },
    Interval(Interval),
    Disconnect {
        unix_ms: u64,
        conn: u64,
        /// client_closed, duration_reached, network_pull, tuner_stopped, read_error.
        reason: String,
    },
    /// A stream request the tuner turned away.
    Rejected {
        unix_ms: u64,
        channel: String,
        status: u16,
        reason: String,
    },
    /// A plan entry taking effect or ending. `phase` is start, end or at.
    Fault {
        unix_ms: u64,
        fault: String,
        phase: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        channel: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        conn: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        seconds: Option<f64>,
    },
    TunerStop {
        unix_ms: u64,
        /// shutdown, die, kill.
        reason: String,
    },
    TunerRestart {
        unix_ms: u64,
    },
}

#[derive(Default)]
struct Inner {
    events: Vec<Event>,
    open: HashMap<u64, Interval>,
    sink: Option<std::fs::File>,
}

#[derive(Default)]
pub struct GroundTruth {
    inner: Mutex<Inner>,
}

impl GroundTruth {
    pub fn with_log(file: Option<std::fs::File>) -> GroundTruth {
        GroundTruth {
            inner: Mutex::new(Inner {
                sink: file,
                ..Inner::default()
            }),
        }
    }

    pub fn record(&self, event: Event) {
        Self::push(&mut self.inner.lock().unwrap(), event);
    }

    fn push(inner: &mut Inner, event: Event) {
        if let Some(sink) = &mut inner.sink
            && let Ok(mut line) = serde_json::to_vec(&event)
        {
            line.push(b'\n');
            let _ = sink.write_all(&line);
        }
        inner.events.push(event);
    }

    /// The connection's output changed to `state` at `at_ms`: close its open
    /// interval and start the next. A repeat of the current state is a no-op.
    pub fn transition(&self, template: &Interval, state: State, fault: Option<&str>, at_ms: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(open) = inner.open.get(&template.conn)
            && open.state == state
            && open.fault.as_deref() == fault
        {
            return;
        }
        Self::close_locked(&mut inner, template.conn, at_ms);
        inner.open.insert(
            template.conn,
            Interval {
                state,
                fault: fault.map(str::to_string),
                start_unix_ms: at_ms,
                end_unix_ms: at_ms,
                packets_sent: 0,
                packets_dropped: 0,
                ..template.clone()
            },
        );
    }

    pub fn count(&self, conn: u64, sent: u32, dropped: u32) {
        if let Some(open) = self.inner.lock().unwrap().open.get_mut(&conn) {
            open.packets_sent += u64::from(sent);
            open.packets_dropped += u64::from(dropped);
        }
    }

    fn close_locked(inner: &mut Inner, conn: u64, at_ms: u64) {
        if let Some(mut done) = inner.open.remove(&conn) {
            done.end_unix_ms = at_ms.max(done.start_unix_ms);
            Self::push(inner, Event::Interval(done));
        }
    }

    pub fn close(&self, conn: u64, at_ms: u64) {
        Self::close_locked(&mut self.inner.lock().unwrap(), conn, at_ms);
    }

    /// Close every open interval now (the tuner is going down).
    pub fn close_all(&self) {
        let mut inner = self.inner.lock().unwrap();
        let now = unix_ms();
        let conns: Vec<u64> = inner.open.keys().copied().collect();
        for conn in conns {
            Self::close_locked(&mut inner, conn, now);
        }
        if let Some(sink) = &mut inner.sink {
            let _ = sink.flush();
        }
    }

    pub fn events(&self) -> Vec<Event> {
        self.inner.lock().unwrap().events.clone()
    }

    /// Every interval so far, oldest first; ones still open end now.
    pub fn intervals(&self) -> Vec<Interval> {
        let inner = self.inner.lock().unwrap();
        let now = unix_ms();
        let mut all: Vec<Interval> = inner
            .events
            .iter()
            .filter_map(|e| match e {
                Event::Interval(i) => Some(i.clone()),
                _ => None,
            })
            .collect();
        all.extend(inner.open.values().map(|i| Interval {
            end_unix_ms: now.max(i.start_unix_ms),
            ..i.clone()
        }));
        all.sort_by_key(|i| (i.start_unix_ms, i.conn));
        all
    }

    /// Milliseconds of `state` on `channel`, summed over connections.
    pub fn millis(&self, channel: &str, state: State) -> u64 {
        self.intervals()
            .iter()
            .filter(|i| i.channel == channel && i.state == state)
            .map(Interval::millis)
            .sum()
    }
}

/// Milliseconds during which at least one connection had `channel` in `state`
/// (overlapping connections counted once).
pub fn covered_millis(intervals: &[Interval], channel: &str, state: State) -> u64 {
    let mut spans: Vec<(u64, u64)> = intervals
        .iter()
        .filter(|i| i.channel == channel && i.state == state)
        .map(|i| (i.start_unix_ms, i.end_unix_ms))
        .collect();
    spans.sort_unstable();
    let (mut total, mut reach) = (0, 0);
    for (a, b) in spans {
        let a = a.max(reach);
        if b > a {
            total += b - a;
            reach = b;
        }
    }
    total
}

/// Read a JSONL log written by the binary.
pub fn read_log(text: &str) -> Result<Vec<Event>, String> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).map_err(|e| format!("ground-truth log: {e}: {l}")))
        .collect()
}
