//! The re-encode worker process: Seer's own executable, started with
//! [`FLAG`], works through the re-encode queue with no window, so a
//! re-encode goes on after the app quits (`seer_core::worker`). Being the
//! app's own executable, it has the app's access to files and disks.
//!
//! [`start`] begins one, detached from the app. Where the queue, the
//! working folder and the worker lock are is said here, for both.

use crate::platform;
use seer_core::queue::{self, Queue, Workplace};
use std::path::PathBuf;

/// The argument that makes Seer's executable the worker.
pub const FLAG: &str = "--reencode-worker";

/// The re-encode queue's database.
pub fn queue_file() -> Option<PathBuf> {
    crate::state::data_file("queue.sqlite")
}

/// The lock a running worker holds.
pub fn lock_file() -> PathBuf {
    crate::state::data_file("worker.lock").unwrap_or_default()
}

/// Where re-encodes write their new files.
pub fn workplace() -> Workplace {
    Workplace {
        folder: crate::state::data_file("Re-encoding").unwrap_or_default(),
        reserve: queue::RESERVE,
    }
}

/// Starts a worker. It works through whatever the queue holds, and ends
/// at once when another is already running.
pub fn start() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let pid = seer_core::worker::spawn(&exe, &[FLAG])?;
    log::info!("re-encode worker {pid} started");
    Ok(())
}

/// The worker process: one run through the queue, then it ends. Gives the
/// process's exit status.
pub fn main() -> i32 {
    let signalled = seer_core::worker::stop_on_signals();
    let Some(file) = queue_file() else {
        log::error!("re-encode worker: there is no place for the queue");
        return 1;
    };
    let queue = match Queue::open(&file) {
        Ok(queue) => queue,
        Err(e) => {
            log::error!("re-encode worker: {e:#}");
            return 1;
        }
    };
    // The Mac stays awake while there is work in hand.
    let _awake = platform::keep_awake("Re-encoding videos");
    let served = seer_core::worker::serve(
        &queue,
        &workplace(),
        &lock_file(),
        signalled,
        seer_core::worker::EVERY,
    );
    match served {
        Ok(_) => 0,
        Err(e) => {
            log::error!("re-encode worker: {e:#}");
            1
        }
    }
}
