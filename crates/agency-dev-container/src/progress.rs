//! A progress bar on stderr for slow steps whose progress can only be measured from the
//! outside (e.g. a file growing), drawn only when stderr is a terminal.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const WIDTH: usize = 30;
const TICK: Duration = Duration::from_millis(200);

/// A bar of `measure()` against `total`, redrawn until it's [finished](Self::finish) or
/// dropped, which clears it.
pub(crate) struct Bar {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Bar {
    /// Starts drawing once `measure()` reaches `show_from` (0: right away). The bar never
    /// shows more than 99% of an estimated `total`.
    pub fn start(total: u64, show_from: u64, measure: impl Fn() -> u64 + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(0));
        let draw = std::io::stderr().is_terminal();
        let thread = {
            let (stop, peak) = (stop.clone(), peak.clone());
            std::thread::spawn(move || {
                let started = Instant::now();
                let mut drawn = false;
                while !stop.load(Ordering::Relaxed) {
                    let done = measure();
                    peak.fetch_max(done, Ordering::Relaxed);
                    if draw && done >= show_from {
                        // Erase to end of line: the line can get shorter (e.g. "994.0 MB" -> "1.0 GB").
                        eprint!("\r{}\x1b[K", line(done, total, started.elapsed()));
                        let _ = std::io::stderr().flush();
                        drawn = true;
                    }
                    std::thread::sleep(TICK);
                }
                if drawn {
                    eprint!("\r\x1b[2K");
                    let _ = std::io::stderr().flush();
                }
            })
        };
        Self { stop, peak, thread: Some(thread) }
    }

    /// Clears the bar and returns the most `measure()` reported.
    pub fn finish(mut self) -> u64 {
        self.stop();
        self.peak.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Bar {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `  [██████░░░░]  48%  1.3 GB / 2.7 GB  0:21`
fn line(done: u64, total: u64, elapsed: Duration) -> String {
    let fraction = if total == 0 { 0.0 } else { (done as f64 / total as f64).min(0.99) };
    let filled = (fraction * WIDTH as f64) as usize;
    let secs = elapsed.as_secs();
    format!(
        "  [{}{}] {:>3}%  {} / {}  {}:{:02}",
        "█".repeat(filled),
        "░".repeat(WIDTH - filled),
        (fraction * 100.0) as u32,
        size(done),
        size(total),
        secs / 60,
        secs % 60
    )
}

/// A byte count for people, e.g. `1.3 GB`.
pub(crate) fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The size of file `path`, or 0 if it doesn't exist.
pub(crate) fn file_size(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}
