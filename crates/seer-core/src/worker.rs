//! The re-encode worker: a process of its own that works through the
//! re-encode queue, so that quitting the app, or the app crashing, leaves
//! the re-encode going.
//!
//! A worker is started by the app, which asks for it in the database
//! ([`Queue::ask_for_worker`]) and then starts it ([`spawn`], detached
//! from itself, or through the system), or by the system itself: at
//! login, when a disk is mounted, or again after a worker crashed. The
//! worker [`serve`]s: it takes the worker lock, works through the queue as
//! one [`Run`] for each ask, writes down how far it has got every moment,
//! and reads what the app asks of it (pause, end after the file in hand,
//! stop). One the app didn't ask for carries on only with what was left
//! by a run that didn't end of its own accord or waited for a disk that is
//! back ([`resumable`]); otherwise it ends at once, writing nothing. The
//! app [`follow`]s the run from the same database, into a `Progress` of
//! its own, whether it started the run or found it going.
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

/// How often a worker waiting for the app to finish rewriting files looks
/// again.
const TURN_EVERY: Duration = Duration::from_millis(500);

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
/// through what is unfinished while an ask is waiting or the run before is
/// [`resumable`]; writing down how far each run has got every moment.
/// Each run waits for the rewrite turn at `turn`, which the app holds
/// while it rewrites files itself. Stops, as if asked to, once
/// `signalled` is set. `began` is called before the first run, if there
/// is one. Gives the last run's id, or `None` when it ran none (another
/// worker held the lock, or there was nothing to do).
pub fn serve(
    queue: &Queue,
    workplace: &Workplace,
    lock: &Path,
    turn: &Path,
    signalled: &AtomicBool,
    every: Duration,
    began: impl FnOnce(),
) -> Result<Option<i64>> {
    let mut began = Some(began);
    let mut last = None;
    loop {
        let Some(held) = Lock::wait(lock, LOCK_WAIT)? else {
            // The one holding it takes up what was asked before it ends.
            log::info!("re-encode worker: another is running");
            return Ok(last);
        };
        loop {
            queue.end_interrupted()?;
            // Read before the queue is, so that files queued with the ask
            // are in the run that takes it up.
            let (asked, taken) = queue.asks()?;
            let why = match asked > taken {
                true => Some("asked for"),
                // After a run of its own, only files whose disk came back
                // while it ran are carried on with.
                false => resumable(queue)?,
            };
            let Some(why) = why else {
                break;
            };
            if let Some(began) = began.take() {
                began();
            }
            let Some(_turn) = take_turn(turn, signalled)? else {
                return Ok(last);
            };
            last = Some(run_once(queue, workplace, signalled, every, why, asked)?);
            if signalled.load(Ordering::Relaxed) {
                return Ok(last);
            }
        }
        drop(held);
        // An ask written as the lock was let go would find this worker
        // holding it and leave it to this one, so it is looked for again.
        if !queue.asks_waiting()? {
            return Ok(last);
        }
    }
}

/// Takes the rewrite turn at `turn`, waiting for as long as the app is
/// rewriting files; `None` if `signalled` is set meanwhile.
fn take_turn(turn: &Path, signalled: &AtomicBool) -> Result<Option<Lock>> {
    let mut said = false;
    loop {
        if let Some(lock) = Lock::take(turn)? {
            return Ok(Some(lock));
        }
        if signalled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if !said {
            said = true;
            log::info!("re-encode worker: waiting for Seer to finish rewriting files");
        }
        std::thread::sleep(TURN_EVERY);
    }
}

/// Why a worker the app didn't ask for should carry on, if it should: the
/// latest run left files whose disks are here, and it was cut off or
/// stopped by the system (logging out), or it waited for a disk that is
/// back. Never a run the person stopped or paused, nor after two runs in
/// a row were cut off, which would happen again: those wait for the app.
pub fn resumable(queue: &Queue) -> Result<Option<&'static str>> {
    let runs = queue.latest_runs(2)?;
    let Some(latest) = runs.first() else {
        return Ok(None);
    };
    if latest.held_by_person() || latest.ended.is_none() {
        return Ok(None);
    }
    if runs.len() == 2 && runs.iter().all(|run| run.cut) {
        log::warn!(
            "re-encode worker: runs {} and {} were both cut off; left for Seer",
            runs[1].id,
            latest.id
        );
        return Ok(None);
    }
    let here: Vec<_> = queue
        .unfinished()?
        .into_iter()
        .filter(|entry| entry.location().is_some())
        .collect();
    if here.is_empty() {
        return Ok(None);
    }
    let stopped = latest
        .outcome
        .as_ref()
        .is_some_and(|outcome| outcome.cancelled);
    Ok(if latest.cut {
        Some("carrying on after run cut off")
    } else if stopped {
        Some("carrying on after run stopped by the system")
    } else if here.iter().any(|entry| latest.away.contains(&entry.volume)) {
        Some("a disk it waited for is back")
    } else {
        None
    })
}

/// One run through the queue, as [`serve`] does it, for `why`, taking up
/// the asks up to `asked`. Gives its id.
fn run_once(
    queue: &Queue,
    workplace: &Workplace,
    signalled: &AtomicBool,
    every: Duration,
    why: &str,
    asked: i64,
) -> Result<i64> {
    let entries = queue.unfinished()?;
    // Disks away as it begins, whose files are passed over: if one comes
    // back while it runs, the next run takes them up.
    let mut away = queue.away().unwrap_or_else(|e| {
        log::warn!("re-encode worker: {e:#}");
        Vec::new()
    });
    let ids: Vec<i64> = entries.iter().map(|entry| entry.id).collect();
    let paths: Vec<_> = entries
        .iter()
        .map(|entry| entry.location().unwrap_or_else(|| entry.path.clone()))
        .collect();
    let id = queue.begin_run(std::process::id(), &paths)?;
    queue.take_asks(id, asked)?;
    log::info!(
        "re-encode worker: run {id} began ({why}), {}",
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
    away.extend(queue.away().unwrap_or_else(|e| {
        log::warn!("re-encode worker: {e:#}");
        Vec::new()
    }));
    away.sort();
    away.dedup();
    queue.end_run(id, &progress.snapshot(), &outcome, saved, &away)?;
    log::info!(
        "re-encode worker: run {id} ended: {} done, {} not, saved {}{}",
        outcome.done,
        outcome.failed.len(),
        crate::format::size(saved),
        if outcome.cancelled { ", stopped" } else { "" }
    );
    Ok(id)
}

/// Which run the app follows.
#[derive(Clone, Copy, Debug)]
pub enum Target {
    /// One it found going.
    Run(i64),
    /// The one a worker it has just asked for will begin: the first begun
    /// after the run of this id (or after none), or one going meanwhile
    /// (begun, say, by a worker the system started as a disk came back).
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
                // Going only while its worker holds the lock: one cut off
                // is not taken for it.
                Ok(Some(run)) if run.ended.is_none() && running(lock) => Some(run.id),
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
        turn: PathBuf,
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
            turn: root.join("rewrite.lock"),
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

    /// Serves as a worker would, with nothing signalled.
    fn serve_now(f: &Fixture) -> Option<i64> {
        let stop = AtomicBool::new(false);
        serve(
            &f.queue,
            &f.workplace,
            &f.lock,
            &f.turn,
            &stop,
            EVERY,
            || {},
        )
        .unwrap()
    }

    /// Writes down a run over the fixture's files that ended as `outcome`
    /// says, with `asked` asked of it, done to nothing.
    fn ended_run(f: &Fixture, outcome: Outcome, asked: Asked, away: &[String]) -> i64 {
        let id = f.queue.begin_run(1, &f.originals).unwrap();
        f.queue.ask(id, asked).unwrap();
        let shown = Progress::default();
        shown.list(&f.originals);
        f.queue
            .end_run(id, &shown.snapshot(), &outcome, 0, away)
            .unwrap();
        id
    }

    fn stopped() -> Outcome {
        Outcome {
            cancelled: true,
            ..Outcome::default()
        }
    }

    #[test]
    fn a_run_is_written_down_from_beginning_to_end() {
        let f = fixture();
        f.queue.ask_for_worker().unwrap();
        let id = serve_now(&f).expect("the lock was free");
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
        f.queue.ask_for_worker().unwrap();
        assert_eq!(serve_now(&f), None);
        assert_eq!(f.queue.latest_run().unwrap(), None);
        // The ask is left for the one running.
        assert!(f.queue.asks_waiting().unwrap());
    }

    #[test]
    fn a_run_asked_to_stop_begins_nothing() {
        let f = fixture();
        f.queue.ask_for_worker().unwrap();
        let signalled = AtomicBool::new(true);
        let id = serve(
            &f.queue,
            &f.workplace,
            &f.lock,
            &f.turn,
            &signalled,
            EVERY,
            || {},
        )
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
                .end_run(id, &shown.snapshot(), &outcome, 99, &[])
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
    fn the_app_asking_for_a_worker_follows_a_run_already_going() {
        let f = fixture();
        let held = Lock::take(&f.lock).unwrap().unwrap();
        let id = f.queue.begin_run(1, &f.originals).unwrap();
        let shown = Progress::default();
        shown.list(&f.originals);
        f.queue.record(id, &shown.snapshot()).unwrap();
        let progress = Progress::default();
        let followed = std::thread::scope(|scope| {
            let following = scope.spawn(|| {
                follow(
                    &f.queue,
                    &f.lock,
                    Target::After(Some(id)),
                    &progress,
                    &Controls::default(),
                    Duration::from_millis(10),
                    START_WAIT,
                )
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while progress.detail().items != 2 {
                assert!(Instant::now() < deadline, "never followed");
                std::thread::sleep(Duration::from_millis(5));
            }
            f.queue
                .end_run(id, &shown.snapshot(), &Outcome::default(), 0, &[])
                .unwrap();
            drop(held);
            following.join().unwrap()
        });
        assert_eq!(followed.run, Some(id));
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

    #[test]
    fn a_worker_no_one_asked_for_ends_at_once_with_nothing_to_carry_on() {
        let f = fixture();
        assert_eq!(serve_now(&f), None);
        assert_eq!(f.queue.latest_run().unwrap(), None, "nothing written");
        // A run that ended of its own accord is not begun again.
        let id = ended_run(&f, Outcome::default(), Asked::default(), &[]);
        assert_eq!(serve_now(&f), None);
        assert_eq!(f.queue.latest_run().unwrap().unwrap().id, id);
    }

    #[test]
    fn a_worker_no_one_asked_for_leaves_what_the_person_stopped_or_paused() {
        for asked in [
            Asked {
                stop: true,
                ..Asked::default()
            },
            Asked {
                finish: true,
                ..Asked::default()
            },
            Asked {
                pause: true,
                ..Asked::default()
            },
        ] {
            let f = fixture();
            let id = ended_run(&f, stopped(), asked, &[]);
            assert_eq!(serve_now(&f), None, "{asked:?}");
            assert_eq!(f.queue.latest_run().unwrap().unwrap().id, id);
        }
    }

    #[test]
    fn a_worker_no_one_asked_for_carries_on_after_logging_out_or_a_crash() {
        // Stopped by the system: logging out.
        let f = fixture();
        let before = ended_run(&f, stopped(), Asked::default(), &[]);
        let id = serve_now(&f).expect("carried on");
        assert!(id > before);
        assert_eq!(f.queue.unfinished().unwrap(), Vec::new());

        // Cut off: a crash, the worker's run still going.
        let f = fixture();
        let before = f.queue.begin_run(1, &f.originals).unwrap();
        let id = serve_now(&f).expect("carried on");
        assert!(id > before);
        assert!(f.queue.run(before).unwrap().unwrap().cut);
        assert_eq!(f.queue.unfinished().unwrap(), Vec::new());
    }

    #[test]
    fn a_worker_cut_off_twice_running_is_left_for_the_app() {
        let f = fixture();
        f.queue.begin_run(1, &f.originals).unwrap();
        f.queue.end_interrupted().unwrap();
        let last = f.queue.begin_run(1, &f.originals).unwrap();
        assert_eq!(serve_now(&f), None);
        assert!(f.queue.run(last).unwrap().unwrap().cut);
        assert_eq!(f.queue.unfinished().unwrap().len(), 2);
        // Asked for, it runs.
        f.queue.ask_for_worker().unwrap();
        assert!(serve_now(&f).is_some());
        assert_eq!(f.queue.unfinished().unwrap(), Vec::new());
    }

    #[test]
    fn a_worker_no_one_asked_for_takes_up_files_whose_disk_is_back() {
        let f = fixture();
        let volume = f.queue.unfinished().unwrap()[0].volume.clone();
        ended_run(&f, Outcome::default(), Asked::default(), &[volume]);
        assert!(serve_now(&f).is_some());
        assert_eq!(f.queue.unfinished().unwrap(), Vec::new());
        // What a run waits for is written down as it ends: nothing now.
        assert!(f.queue.latest_run().unwrap().unwrap().away.is_empty());
    }

    #[test]
    fn an_ask_written_while_a_worker_runs_is_taken_up_by_it() {
        let f = fixture();
        f.queue.ask_for_worker().unwrap();
        let stop = AtomicBool::new(false);
        let mut asked = 0;
        let last = serve(
            &f.queue,
            &f.workplace,
            &f.lock,
            &f.turn,
            &stop,
            EVERY,
            || {
                asked = f.queue.ask_for_worker().unwrap();
            },
        )
        .unwrap()
        .unwrap();
        assert!(f.queue.taken(asked).unwrap());
        assert!(!f.queue.asks_waiting().unwrap());
        assert_eq!(f.queue.latest_runs(5).unwrap().len(), 2);
        assert_eq!(f.queue.latest_run().unwrap().unwrap().id, last);
    }

    #[test]
    fn a_worker_waits_its_turn_while_the_app_rewrites_files() {
        let f = fixture();
        f.queue.ask_for_worker().unwrap();
        let rewriting = Lock::take(&f.turn).unwrap().unwrap();
        std::thread::scope(|scope| {
            let serving = scope.spawn(|| serve_now(&f));
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(
                f.queue.latest_run().unwrap(),
                None,
                "began during a rewrite"
            );
            drop(rewriting);
            assert!(serving.join().unwrap().is_some());
        });
        assert_eq!(f.queue.unfinished().unwrap(), Vec::new());
    }

    #[test]
    fn an_ask_is_taken_up_only_once_its_run_has_begun() {
        let f = fixture();
        let ask = f.queue.ask_for_worker().unwrap();
        // A worker cut off before it wrote down that it took the ask.
        let cut = f.queue.begin_run(1, &f.originals).unwrap();
        let id = serve_now(&f).expect("the ask was still waiting");
        assert!(f.queue.run(cut).unwrap().unwrap().cut);
        assert_eq!(f.queue.run(id).unwrap().unwrap().ask, ask);
        assert!(f.queue.taken(ask).unwrap());
    }

    #[test]
    fn an_ask_taken_back_starts_nothing() {
        let f = fixture();
        let ask = f.queue.ask_for_worker().unwrap();
        f.queue.withdraw(ask).unwrap();
        assert_eq!(serve_now(&f), None);
        assert_eq!(f.queue.unfinished().unwrap().len(), 2);
    }
}
