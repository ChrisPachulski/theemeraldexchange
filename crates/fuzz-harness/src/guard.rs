//! What counts as a failure besides a panic: an input that takes too long (a
//! hang or super-linear parse) and one that makes the parser hold far more
//! memory than the input justifies. Time is the CPU time of this process, so a
//! busy machine is not mistaken for a slow parser.

use std::alloc::{GlobalAlloc, Layout, System};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// One request this large is a blowup whatever the input: the process stops
/// with the input saved instead of taking the machine down.
pub const SINGLE_ALLOC_ABORT: usize = 1 << 30;

/// Pass-through allocator that tracks live and peak bytes. A driver installs
/// it with `#[global_allocator]`; without it the memory bound is not checked.
pub struct Counting;

impl Counting {
    fn grew(size: usize) {
        if size >= SINGLE_ALLOC_ABORT {
            die(&format!("allocation of {size} bytes in one request"));
        }
        let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
        PEAK.fetch_max(live, Ordering::Relaxed);
    }
}

// SAFETY: every call forwards to `System` with the caller's layout unchanged;
// the counters are plain atomics and never touch the returned memory.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        INSTALLED.store(true, Ordering::Relaxed);
        Self::grew(layout.size());
        // SAFETY: forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        Self::grew(layout.size());
        // SAFETY: forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            Self::grew(new_size - layout.size());
        } else {
            LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        // SAFETY: forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Per-target bounds. Time and memory are relative to the input's size.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Soft time bound: `time_base` + `time_per_kib` for each KiB of input.
    pub time_base: Duration,
    pub time_per_kib: Duration,
    /// Peak extra heap allowed: `alloc_base` + `alloc_factor` bytes per input byte.
    pub alloc_base: usize,
    pub alloc_factor: usize,
    /// Past this (or twenty times it on the clock, for a parser that waits
    /// forever) the watchdog saves the input and aborts the process.
    pub hang: Duration,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        time_base: Duration::from_millis(1500),
        time_per_kib: Duration::from_millis(40),
        alloc_base: 8 << 20,
        alloc_factor: 512,
        hang: Duration::from_secs(30),
    };

    pub fn time_for(&self, len: usize) -> Duration {
        self.time_base + self.time_per_kib * (len / 1024) as u32
    }

    pub fn alloc_for(&self, len: usize) -> usize {
        self.alloc_base + self.alloc_factor.saturating_mul(len)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    Panic(String),
    Slow { took: Duration, limit: Duration },
    Alloc { peak: usize, limit: usize },
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Panic(m) => write!(f, "panic: {m}"),
            Failure::Slow { took, limit } => {
                write!(
                    f,
                    "slow: took {took:?}, limit {limit:?} for this input size"
                )
            }
            Failure::Alloc { peak, limit } => write!(
                f,
                "allocation blowup: peak {peak} extra bytes, limit {limit} for this input size"
            ),
        }
    }
}

struct Current {
    target: String,
    input: Vec<u8>,
    dir: PathBuf,
}

static CURRENT: Mutex<Option<Current>> = Mutex::new(None);
static STARTED_MS: AtomicU64 = AtomicU64::new(0);
static STARTED_CPU_MS: AtomicU64 = AtomicU64::new(0);
static HANG_MS: AtomicU64 = AtomicU64::new(0);
static LAST_PANIC: Mutex<Option<String>> = Mutex::new(None);
static INIT: Once = Once::new();

fn epoch() -> &'static Instant {
    static E: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    E.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    epoch().elapsed().as_millis() as u64 + 1
}

/// CPU time this process has used, all threads.
fn cpu() -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `t` is a valid timespec for the call to fill in.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// Save the running input and abort: for a hang or a giant allocation, where
/// the target never returns to report it.
fn die(why: &str) -> ! {
    // try_lock: this may run inside the allocator or on the watchdog thread.
    let saved = CURRENT.try_lock().ok().and_then(|cur| {
        let cur = cur.as_ref()?;
        let _ = std::fs::create_dir_all(&cur.dir);
        let path = cur
            .dir
            .join(format!("fatal-{}", crate::corpus::hash_name(&cur.input)));
        std::fs::write(&path, &cur.input).ok()?;
        Some((cur.target.clone(), path))
    });
    match saved {
        Some((target, path)) => eprintln!(
            "FUZZ FATAL target={target}: {why}; input saved to {}",
            path.display()
        ),
        None => eprintln!("FUZZ FATAL: {why}; input could not be saved"),
    }
    std::process::abort();
}

fn init() {
    INIT.call_once(|| {
        let _ = epoch();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Only a target's panic is captured quietly; anything else prints.
            if STARTED_MS.load(Ordering::Relaxed) == 0 {
                previous(info);
                return;
            }
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic".into());
            let at = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_default();
            if let Ok(mut slot) = LAST_PANIC.lock() {
                // The first panic is the cause (a worker's, before a join's).
                slot.get_or_insert(format!("{msg} at {at}"));
            }
        }));
        std::thread::Builder::new()
            .name("fuzz-watchdog".into())
            .spawn(|| {
                loop {
                    std::thread::sleep(Duration::from_millis(250));
                    let started = STARTED_MS.load(Ordering::Relaxed);
                    let hang = HANG_MS.load(Ordering::Relaxed);
                    if started == 0 || hang == 0 {
                        continue;
                    }
                    let clock = now_ms().saturating_sub(started);
                    let used = (cpu().as_millis() as u64)
                        .saturating_sub(STARTED_CPU_MS.load(Ordering::Relaxed));
                    // Between two inputs the marks can be mixed: both must agree.
                    if clock > hang && used > hang || clock > hang * 20 {
                        die(&format!("hang: one input ran past {hang} ms"));
                    }
                }
            })
            .expect("watchdog thread");
    });
}

/// Whether the counting allocator is this process's global allocator.
pub fn allocator_installed() -> bool {
    INSTALLED.load(Ordering::Relaxed)
}

pub struct Outcome {
    pub took: Duration,
    pub peak: usize,
    pub failure: Option<Failure>,
}

/// Run one input under the limits. `artifacts` is where a fatal (hang, giant
/// allocation) input is saved before the process aborts.
pub fn execute(
    target: &str,
    run: fn(&[u8]),
    input: &[u8],
    limits: &Limits,
    artifacts: &std::path::Path,
) -> Outcome {
    init();
    {
        let mut cur = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        match cur.as_mut() {
            Some(c) if c.target == target && c.dir == artifacts => {
                c.input.clear();
                c.input.extend_from_slice(input);
            }
            _ => {
                *cur = Some(Current {
                    target: target.into(),
                    input: input.to_vec(),
                    dir: artifacts.to_path_buf(),
                });
            }
        }
    }
    *LAST_PANIC.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let base = LIVE.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    HANG_MS.store(limits.hang.as_millis() as u64, Ordering::Relaxed);
    let start = cpu();
    STARTED_CPU_MS.store(start.as_millis() as u64, Ordering::Relaxed);
    STARTED_MS.store(now_ms(), Ordering::Relaxed);
    let result = catch_unwind(AssertUnwindSafe(|| run(input)));
    let took = cpu().saturating_sub(start);
    STARTED_MS.store(0, Ordering::Relaxed);
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);

    let time_limit = limits.time_for(input.len());
    let alloc_limit = limits.alloc_for(input.len());
    let failure = if result.is_err() {
        let msg = LAST_PANIC
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| "panic".into());
        Some(Failure::Panic(msg))
    } else if took > time_limit {
        Some(Failure::Slow {
            took,
            limit: time_limit,
        })
    } else if allocator_installed() && peak > alloc_limit {
        Some(Failure::Alloc {
            peak,
            limit: alloc_limit,
        })
    } else {
        None
    };
    Outcome {
        took,
        peak,
        failure,
    }
}
