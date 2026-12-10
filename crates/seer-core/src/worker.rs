//! The re-encode worker: a process of its own that works through the
//! re-encode queue, so that quitting the app, or the app crashing, leaves
//! the re-encode going.
//!
//! The app starts the worker ([`spawn`]), detached from itself, and the
//! worker [`serve`]s: it takes the worker lock, works through the queue as
//! one [`Run`], writes down how far it has got every moment, and reads what
//! the app asks of it (pause, end after the file in hand, stop). The app
//! [`follow`]s the run from the same database, into a `Progress` of its
//! own, whether it started the run or found it going when it opened.
//!
//! The lock says whether a worker is running: the system lets go of it
//! when the worker ends, however it ends. At most one worker holds it.

use crate::job::{Outcome, Progress};
use crate::queue::{self, Asked, Controls, Queue, Run, Workplace};
use anyhow::Result;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How often the worker writes down how far it has got, and the app
/// reads it.
pub const EVERY: Duration = Duration::from_millis(500);

/// How often what the app asks (pause, end after this file, stop) is
/// passed on, each way: soon enough that ending after the file in hand,
/// asked as that file ends, isn't taken for the next one.
const ASK_EVERY: Duration = Duration::from_millis(100);

/// How long a worker waits for the lock: one that has just ended may not
/// yet have let go of it.
const LOCK_WAIT: Duration = match cfg!(test) {
    true => Duration::from_millis(200),
    false => Duration::from_secs(10),
};

/// How long the app waits for a worker it started to begin its run.
pub const START_WAIT: Duration = Duration::from_secs(30);

/// How often the app checks that the worker it follows is still there.
const ALIVE_EVERY: Duration = Duration::from_secs(2);

/// The worker lock, held for as long as this is kept.
pub struct Lock(#[allow(dead_code)] File);

impl Lock {
    /// Takes the lock at `path` if no one holds it.
    pub fn take(path: &Path) -> std::io::Result<Option<Lock>> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(imp::lock(&file)?.then_some(Lock(file)))
    }

    /// Takes the lock at `path`, waiting up to `wait` for whoever holds it
    /// to let go.
    pub fn wait(path: &Path, wait: Duration) -> std::io::Result<Option<Lock>> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(lock) = Lock::take(path)? {
                return Ok(Some(lock));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Whether a worker holds the lock at `path`.
pub fn running(path: &Path) -> bool {
    matches!(Lock::take(path), Ok(None))
}

/// When no worker is running, ends the runs a worker that was cut off
/// left going ([`Queue::end_interrupted`]), holding the lock meanwhile so
/// that no worker begins a run in the middle of it. Says whether no
/// worker was running.
pub fn end_interrupted(queue: &Queue, lock: &Path) -> Result<bool> {
    match Lock::take(lock)? {
        Some(_lock) => {
            queue.end_interrupted()?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Starts `program` with `args` as a process of its own, in a session of
/// its own, so that it outlasts this one and no signal meant for this one
/// reaches it. Gives its process id.
pub fn spawn(program: &Path, args: &[&str]) -> std::io::Result<u32> {
    imp::spawn(program, args)
}

/// Sets the flag this gives when the process is asked to end (the person
/// logging out, say), so the worker can stop the way it would be stopped
/// by hand, leaving the file in hand as it was.
pub fn stop_on_signals() -> &'static AtomicBool {
    imp::stop_on_signals()
}

/// Works through the re-encode queue as the worker: takes the lock at
/// `lock`, ends any run a worker that was cut off left going, and runs
/// once through what is unfinished, writing down how far it has got every
/// `every`. Stops, as if asked to, once `signalled` is set. Gives the
/// run's id, or `None` when another worker holds the lock.
pub fn serve(
    queue: &Queue,
    workplace: &Workplace,
    lock: &Path,
    signalled: &AtomicBool,
    every: Duration,
) -> Result<Option<i64>> {
    let Some(_lock) = Lock::wait(lock, LOCK_WAIT)? else {
        log::info!("re-encode worker: another is running");
        return Ok(None);
    };
    queue.end_interrupted()?;
    let entries = queue.unfinished()?;
    let ids: Vec<i64> = entries.iter().map(|entry| entry.id).collect();
    let paths: Vec<_> = entries
        .iter()
        .map(|entry| entry.location().unwrap_or_else(|| entry.path.clone()))
        .collect();
    let id = queue.begin_run(std::process::id(), &paths)?;
    log::info!(
        "re-encode worker: run {id} began, {}",
        crate::format::count(paths.len(), "video")
    );
    let progress = Progress::default();
    // Listed from the first moment, so the app never shows the run with
    // no files; `queue::run` lists them again, the same.
    progress.list(&paths);
    let controls = Controls::default();
    let ended = AtomicBool::new(false);
    let record = || {
        if let Err(e) = queue.record(id, &progress.snapshot()) {
            log::warn!("re-encode worker: {e:#}");
        }
    };
    let read_asked = || {
        let asked = queue.asked(id).unwrap_or_else(|e| {
            log::warn!("re-encode worker: {e:#}");
            Asked::default()
        });
        controls.pause.store(asked.pause, Ordering::Relaxed);
        controls
            .finish_current
            .store(asked.finish, Ordering::Relaxed);
        if (asked.stop || signalled.load(Ordering::Relaxed)) && !progress.cancelled() {
            log::info!("re-encode worker: run {id} asked to stop");
            progress.cancel();
        }
    };
    record();
    read_asked();
    let outcome = std::thread::scope(|scope| {
        let syncing = scope.spawn(|| {
            let mut recorded = Instant::now();
            while !ended.load(Ordering::Relaxed) {
                read_asked();
                if recorded.elapsed() >= every {
                    record();
                    recorded = Instant::now();
                }
                std::thread::park_timeout(ASK_EVERY.min(every));
            }
        });
        let outcome = queue::run(queue, workplace, &progress, &controls);
        ended.store(true, Ordering::Relaxed);
        syncing.thread().unpark();
        outcome
    });
    let saved = queue.saved(&ids);
    queue.end_run(id, &progress.snapshot(), &outcome, saved)?;
    log::info!(
        "re-encode worker: run {id} ended: {} done, {} not, saved {}{}",
        outcome.done,
        outcome.failed.len(),
        crate::format::size(saved),
        if outcome.cancelled { ", stopped" } else { "" }
    );
    Ok(Some(id))
}

/// Which run the app follows.
#[derive(Clone, Copy, Debug)]
pub enum Target {
    /// One it found going.
    Run(i64),
    /// The one a worker it has just started will begin: the first begun
    /// after the run of this id (or after none), or one that is going.
    After(Option<i64>),
}

/// How a followed run ended.
#[derive(Debug, Default)]
pub struct Followed {
    /// The run, once it was found.
    pub run: Option<i64>,
    pub outcome: Outcome,
    /// Bytes its finished files came out smaller by.
    pub saved: u64,
}

/// Follows a worker's run until it ends, as the app: `progress` is kept
/// saying what the run says, and what is set on `controls` and
/// `progress`'s stop flag is asked of the run. Reads every `every`. A
/// worker that was cut off ends its run as stopped; one that never begins
/// its run within `start_wait` ends it as failed.
pub fn follow(
    queue: &Queue,
    lock: &Path,
    target: Target,
    progress: &Progress,
    controls: &Controls,
    every: Duration,
    start_wait: Duration,
) -> Followed {
    let began = Instant::now();
    let mut id = match target {
        Target::Run(id) => Some(id),
        Target::After(_) => None,
    };
    let mut pushed: Option<Asked> = None;
    let mut checked: Option<Instant> = None;
    let mut read: Option<Instant> = None;
    loop {
        if id.is_none()
            && let Target::After(after) = target
        {
            id = match queue.latest_run() {
                Ok(Some(run)) if Some(run.id) > after => Some(run.id),
                Ok(_) => None,
                Err(e) => {
                    log::warn!("re-encode: {e:#}");
                    None
                }
            };
            if id.is_none() && began.elapsed() > start_wait && !running(lock) {
                return failed("Seer’s encoder didn’t start. The log says why.");
            }
        }
        if let Some(id) = id {
            let asked = Asked {
                pause: controls.pause.load(Ordering::Relaxed),
                finish: controls.finish_current.load(Ordering::Relaxed),
                stop: progress.cancelled(),
            };
            if pushed != Some(asked) {
                match queue.ask(id, asked) {
                    Ok(()) => pushed = Some(asked),
                    Err(e) => log::warn!("re-encode: {e:#}"),
                }
            }
            if read.is_some_and(|at| at.elapsed() < every) {
                std::thread::sleep(ASK_EVERY.min(every));
                continue;
            }
            read = Some(Instant::now());
            match queue.run(id) {
                Ok(Some(run)) => {
                    if let Some(snapshot) = &run.progress {
                        progress.restore(snapshot);
                    }
                    if let Some(followed) = ended(&run) {
                        return followed;
                    }
                    // The lock is let go only once the run is written down
                    // as ended, so a run still going without it was cut off.
                    if checked.is_none_or(|at| at.elapsed() >= ALIVE_EVERY) {
                        checked = Some(Instant::now());
                        if let Err(e) = end_interrupted(queue, lock) {
                            log::warn!("re-encode: {e:#}");
                        }
                    }
                }
                Ok(None) => return failed("The re-encode is no longer in the queue."),
                Err(e) => log::warn!("re-encode: {e:#}"),
            }
        }
        std::thread::sleep(ASK_EVERY.min(every));
    }
}

/// How `run` ended, once it has.
pub fn ended(run: &Run) -> Option<Followed> {
    run.ended?;
    Some(Followed {
        run: Some(run.id),
        outcome: run.outcome.clone().unwrap_or_default(),
        saved: run.saved,
    })
}

fn failed(reason: &str) -> Followed {
    log::warn!("re-encode: {reason}");
    Followed {
        run: None,
        outcome: Outcome {
            done: 0,
            failed: vec![("The re-encode".to_owned(), reason.to_owned())],
            cancelled: false,
        },
        saved: 0,
    }
}

#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Takes an exclusive lock on `file` without waiting: whether it was
    /// taken. The system lets go of it when the file is closed, or the
    /// process ends.
    pub fn lock(file: &File) -> std::io::Result<bool> {
        // SAFETY: the descriptor is open for as long as `file` is.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EWOULDBLOCK) => Ok(false),
            _ => Err(error),
        }
    }

    pub fn spawn(program: &Path, args: &[&str]) -> std::io::Result<u32> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `setsid` is safe to call between fork and exec.
        unsafe {
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let mut child = command.spawn()?;
        let pid = child.id();
        // Waited for, so that it doesn't linger once it ends while this
        // process is still running.
        std::thread::Builder::new()
            .name("seer:worker".into())
            .spawn(move || {
                child.wait().ok();
            })?;
        Ok(pid)
    }

    static SIGNALLED: AtomicBool = AtomicBool::new(false);

    extern "C" fn signalled(_: libc::c_int) {
        SIGNALLED.store(true, Ordering::Relaxed);
    }

    pub fn stop_on_signals() -> &'static AtomicBool {
        let handler = signalled as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // SAFETY: the handler only stores to an atomic, which is safe in a
        // signal handler.
        unsafe {
            libc::signal(libc::SIGTERM, handler);
            libc::signal(libc::SIGINT, handler);
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        }
        &SIGNALLED
    }
}

#[cfg(not(unix))]
mod imp {
    use std::fs::File;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    fn unsupported() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "a re-encode in the background needs macOS",
        )
    }

    pub fn lock(_file: &File) -> std::io::Result<bool> {
        Err(unsupported())
    }

    pub fn spawn(_program: &Path, _args: &[&str]) -> std::io::Result<u32> {
        Err(unsupported())
    }

    pub fn stop_on_signals() -> &'static AtomicBool {
        static NEVER: AtomicBool = AtomicBool::new(false);
        &NEVER
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Rule;
    use crate::job::Stage as Item;
    use crate::queue::Stage;
    use crate::transcode::{Encoder, Quality, Recipe};
    use std::path::PathBuf;

    const RECIPE: Recipe = Recipe {
        stream: 0,
        width: 320,
        height: 180,
        encoder: Encoder::Fast,
        quality: Quality::Balanced,
        audio: Rule::Keep,
    };

    /// A queue on disk with two files already encoded (so nothing here
    /// encodes), a working folder, and a lock.
    struct Fixture {
        _dir: tempfile::TempDir,
        file: PathBuf,
        queue: Queue,
        workplace: Workplace,
        lock: PathBuf,
        originals: Vec<PathBuf>,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let folder = root.join("work");
        std::fs::create_dir(&folder).unwrap();
        let file = root.join("queue.sqlite");
        let queue = Queue::open(&file).unwrap();
        let mut originals = Vec::new();
        for name in ["A.mkv", "B.mkv"] {
            let original = root.join(name);
            std::fs::write(&original, vec![b'o'; 4000]).unwrap();
            let entry = queue.add(&original, &RECIPE).unwrap();
            let work = folder.join(format!("{}.mkv", entry.id));
            std::fs::write(&work, "the new film").unwrap();
            queue
                .db_for_tests()
                .execute(
                    "UPDATE queue SET stage = 'encoded', work = ?2, staged = 1 WHERE id = ?1",
                    rusqlite::params![entry.id, work.to_string_lossy()],
                )
                .unwrap();
            originals.push(original);
        }
        Fixture {
            file,
            queue,
            workplace: Workplace { folder, reserve: 0 },
            lock: root.join("worker.lock"),
            originals,
            _dir: dir,
        }
    }

    #[test]
    fn one_worker_holds_the_lock_until_it_ends() {
        let f = fixture();
        assert!(!running(&f.lock));
        let held = Lock::take(&f.lock).unwrap().expect("free");
        assert!(running(&f.lock));
        assert!(Lock::take(&f.lock).unwrap().is_none());
        assert!(
            Lock::wait(&f.lock, Duration::from_millis(150))
                .unwrap()
                .is_none()
        );
        drop(held);
        assert!(!running(&f.lock));
    }

    #[test]
    fn a_run_is_written_down_from_beginning_to_end() {
        let f = fixture();
        let stop = AtomicBool::new(false);
        let id = serve(&f.queue, &f.workplace, &f.lock, &stop, EVERY)
            .unwrap()
            .expect("the lock was free");
        // Another process reads it as the app would.
        let queue = Queue::open(&f.file).unwrap();
        let run = queue.run(id).unwrap().unwrap();
        assert!(run.ended.is_some());
        assert_eq!(run.files, f.originals);
        let outcome = run.outcome.clone().unwrap();
        assert_eq!((outcome.done, outcome.cancelled), (2, false));
        assert_eq!(run.saved, 2 * (4000 - 12));
        let progress = run.progress.clone().unwrap();
        assert!(progress.items.iter().all(|item| item.stage == Item::Done));
        assert!(!run.seen);
        queue.saw(id).unwrap();
        assert!(queue.latest_run().unwrap().unwrap().seen);
        assert!(!running(&f.lock), "the lock goes with the run");
        for original in &f.originals {
            assert_eq!(std::fs::read(original).unwrap(), b"the new film");
        }
    }

    #[test]
    fn a_worker_finds_another_running_and_leaves_it_be() {
        let f = fixture();
        let _held = Lock::take(&f.lock).unwrap().unwrap();
        // Waits for the lock first; not for long here.
        let queue = &f.queue;
        let stop = AtomicBool::new(false);
        let served = std::thread::scope(|scope| {
            let waiting =
                scope.spawn(|| serve(queue, &f.workplace, &f.lock, &stop, EVERY).unwrap());
            waiting.join().unwrap()
        });
        assert_eq!(served, None);
        assert_eq!(f.queue.latest_run().unwrap(), None);
    }

    #[test]
    fn a_run_asked_to_stop_begins_nothing() {
        let f = fixture();
        let signalled = AtomicBool::new(true);
        let id = serve(&f.queue, &f.workplace, &f.lock, &signalled, EVERY)
            .unwrap()
            .unwrap();
        let run = f.queue.run(id).unwrap().unwrap();
        assert!(run.outcome.unwrap().cancelled);
        assert!(
            f.queue
                .unfinished()
                .unwrap()
                .iter()
                .all(|entry| entry.stage == Stage::Encoded)
        );
    }

    #[test]
    fn the_app_follows_a_run_and_its_asking_reaches_the_worker() {
        let f = fixture();
        // A worker in this process, begun as the app asks.
        let held = Lock::take(&f.lock).unwrap().unwrap();
        let id = f.queue.begin_run(1, &f.originals).unwrap();
        let shown = Progress::default();
        shown.list(&f.originals);
        shown.size(0, 4000, 1);
        f.queue.record(id, &shown.snapshot()).unwrap();
        let progress = Progress::default();
        let controls = Controls::default();
        controls.pause.store(true, Ordering::Relaxed);
        let followed = std::thread::scope(|scope| {
            let following = scope.spawn(|| {
                follow(
                    &f.queue,
                    &f.lock,
                    Target::After(None),
                    &progress,
                    &controls,
                    Duration::from_millis(10),
                    START_WAIT,
                )
            });
            // What the app sets is asked of the run.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !f.queue.asked(id).unwrap().pause || progress.detail().bytes_total != 4000 {
                assert!(Instant::now() < deadline, "never asked, or never shown");
                std::thread::sleep(Duration::from_millis(5));
            }
            progress.cancel();
            while !f.queue.asked(id).unwrap().stop {
                assert!(Instant::now() < deadline, "never asked to stop");
                std::thread::sleep(Duration::from_millis(5));
            }
            shown.stage(0, Item::Done);
            let outcome = Outcome {
                done: 1,
                failed: Vec::new(),
                cancelled: true,
            };
            f.queue
                .end_run(id, &shown.snapshot(), &outcome, 99)
                .unwrap();
            drop(held);
            following.join().unwrap()
        });
        assert_eq!(followed.run, Some(id));
        assert_eq!(followed.saved, 99);
        assert!(followed.outcome.cancelled);
        assert_eq!(progress.items(0, 1)[0].stage, Item::Done);
    }

    #[test]
    fn a_worker_cut_off_has_its_run_ended_as_stopped() {
        let f = fixture();
        let id = f.queue.begin_run(1, &f.originals).unwrap();
        let shown = Progress::default();
        shown.list(&f.originals);
        shown.stage(0, Item::Done);
        shown.stage(1, Item::Active);
        shown.begin_file("B.mkv");
        f.queue.record(id, &shown.snapshot()).unwrap();
        // No one holds the lock: the worker is gone.
        let followed = follow(
            &f.queue,
            &f.lock,
            Target::Run(id),
            &Progress::default(),
            &Controls::default(),
            Duration::from_millis(10),
            START_WAIT,
        );
        assert_eq!(followed.run, Some(id));
        assert_eq!(followed.outcome.done, 1);
        assert!(followed.outcome.cancelled);
        let progress = f.queue.run(id).unwrap().unwrap().progress.unwrap();
        assert_eq!(progress.items[1].stage, Item::Waiting);
        assert_eq!(progress.active, None);
    }

    #[test]
    fn a_worker_that_never_begins_is_said_to_have_failed() {
        let f = fixture();
        let followed = follow(
            &f.queue,
            &f.lock,
            Target::After(None),
            &Progress::default(),
            &Controls::default(),
            Duration::from_millis(10),
            Duration::from_millis(50),
        );
        assert_eq!(followed.run, None);
        assert!(followed.outcome.failed[0].1.contains("didn’t start"));
    }
}
