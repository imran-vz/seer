//! What Seer writes down for itself: when it (or its re-encode worker)
//! starts and quits, each job's start and end, warnings, and any panic
//! with where it happened and its backtrace, one line per entry with the
//! time in UTC. The file is
//! `platform::log_file`; it starts afresh once it passes a megabyte.
//!
//! Seer's own entries are kept from Info up; other crates' from Warn.

use std::io::Write as _;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// How big the log gets before it starts afresh at the next launch.
const LIMIT: u64 = 1 << 20;

struct FileLog(Mutex<std::fs::File>);

impl log::Log for FileLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        match metadata.target().starts_with("seer") {
            true => metadata.level() <= log::Level::Info,
            false => metadata.level() <= log::Level::Warn,
        }
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!(
            "{} {:<5} {}: {}\n",
            timestamp(SystemTime::now()),
            record.level(),
            record.target(),
            record.args()
        );
        if let Ok(mut file) = self.0.lock() {
            file.write_all(line.as_bytes()).ok();
        }
    }

    fn flush(&self) {
        if let Ok(mut file) = self.0.lock() {
            file.flush().ok();
        }
    }
}

/// Starts the log and records panics in it. Seer and its re-encode
/// worker write to the same file. Without a place to write, Seer runs
/// without one.
pub fn init() {
    let Some(path) = crate::platform::log_file() else {
        return;
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    let full = std::fs::metadata(&path).is_ok_and(|meta| meta.len() > LIMIT);
    // Always appended to, since the app and its worker both write here.
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path);
    let Ok(file) = file else {
        return;
    };
    if full {
        file.set_len(0).ok();
    }
    if log::set_boxed_logger(Box::new(FileLog(Mutex::new(file)))).is_err() {
        return;
    }
    log::set_max_level(log::LevelFilter::Info);
    let earlier = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let backtrace = std::backtrace::Backtrace::force_capture();
        log::error!(
            "panic on thread “{}”: {info}\n{backtrace}",
            thread.name().unwrap_or("unnamed")
        );
        log::logger().flush();
        earlier(info);
    }));
}

/// Writes down that `who` (Seer, or its re-encode worker) has started. A
/// worker the system started for nothing says nothing.
pub fn started(who: &str) {
    log::info!(
        "{who} {} started (process {})",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    );
}

/// `time` in UTC as "2026-12-07 17:26:23Z".
fn timestamp(time: SystemTime) -> String {
    let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = civil(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// The calendar date `days` after 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::timestamp;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn times_are_written_in_utc() {
        let at = |seconds| timestamp(UNIX_EPOCH + Duration::from_secs(seconds));
        assert_eq!(at(0), "1970-01-01 00:00:00Z");
        assert_eq!(at(951_782_400), "2000-02-29 00:00:00Z");
        assert_eq!(at(1_796_664_383), "2026-12-07 17:26:23Z");
    }
}
