//! Timestamps and counters for the A/B measurements. Off unless `OMASIUM_RUNE_TRACE` names a file;
//! then each milestone and the final presentation counters are appended as JSON lines.
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// What the page presenter did, on any thread.
#[derive(Default)]
pub struct Counters {
    pub dmabuf_frames: AtomicU64,
    pub software_frames: AtomicU64,
    /// Page pixels that crossed the CPU into a texture. Zero is what "zero-copy" has to mean.
    pub cpu_upload_bytes: AtomicU64,
    pub slots_released: AtomicU64,
    pub import_failures: AtomicU64,
    pub pools: AtomicU64,
}

pub static COUNTERS: Counters = Counters {
    dmabuf_frames: AtomicU64::new(0),
    software_frames: AtomicU64::new(0),
    cpu_upload_bytes: AtomicU64::new(0),
    slots_released: AtomicU64::new(0),
    import_failures: AtomicU64::new(0),
    pools: AtomicU64::new(0),
};

struct Log {
    file: Mutex<(File, HashSet<&'static str>)>,
}

static LOG: OnceLock<Option<Log>> = OnceLock::new();

pub fn start() {
    LOG.get_or_init(|| {
        let path = std::env::var_os("OMASIUM_RUNE_TRACE").filter(|p| !p.is_empty())?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()?;
        Some(Log {
            file: Mutex::new((file, HashSet::new())),
        })
    });
    once("main");
}

fn unix_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1e3)
}

/// Records the first time `event` happens.
pub fn once(event: &'static str) {
    let Some(Some(log)) = LOG.get() else { return };
    let mut log = log.file.lock().unwrap();
    if log.1.insert(event) {
        let _ = writeln!(log.0, r#"{{"event":"{event}","unix_ms":{:.3}}}"#, unix_ms());
    }
}

/// Appends the counters so far.
pub fn counters() {
    let Some(Some(log)) = LOG.get() else { return };
    let c = &COUNTERS;
    let line = serde_json::json!({
        "event": "counters",
        "unix_ms": unix_ms(),
        "dmabuf_frames": c.dmabuf_frames.load(Relaxed),
        "software_frames": c.software_frames.load(Relaxed),
        "cpu_upload_bytes": c.cpu_upload_bytes.load(Relaxed),
        "slots_released": c.slots_released.load(Relaxed),
        "import_failures": c.import_failures.load(Relaxed),
        "pools": c.pools.load(Relaxed),
    });
    let _ = writeln!(log.file.lock().unwrap().0, "{line}");
}

pub fn finish() {
    counters();
}
