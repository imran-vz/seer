//! Long work that runs on its own while the app stays in use: copies and
//! moves, and rewrites of files in place (stream names put right, streams
//! left out). Every kind is started the same way, reports through one
//! [`Progress`], is stopped with one flag and ends the same way, so the
//! status bar, the activity popover and View › Show Activity show them all
//! alike. A sheet or a pane that starts a job only shows it; closing the
//! view leaves the job running. Views observe this entity and repaint.
//!
//! A file is in at most one rewrite at a time: a job is not started on a
//! file another is rewriting ([`Jobs::rewriting`]). Rewrites run one job at
//! a time, since each reads and writes whole files and several at once
//! only slow each other down: a rewrite started while another runs waits
//! its turn, listed and stoppable meanwhile ([`Job::queued`]).
//!
//! A re-encode is a rewrite that takes hours, so it has more to it. Its
//! files are kept in a queue on disk (`seer_core::queue`), and it is done
//! by a process of its own (`worker`), which goes on when the app quits:
//! the job here only follows it, and asks it to pause, to end after the
//! file in hand, or to stop. At launch the app follows a re-encode still
//! going, says how one that ended while it was closed went, and offers
//! to carry on with what a crash or an unplugged disk left unfinished
//! ([`take_up_at_launch`], [`Jobs::disk_arrived`]); while open, it follows
//! a run the system started (`watch`). The computer is kept awake while
//! it runs. One runs at a time.
//!
//! Quitting while jobs run asks first ([`request_quit`]); stopping them
//! leaves a file being rewritten as it was. A re-encode that has begun is
//! not stopped: it goes on without the app. Every job's start and end is
//! written to Seer's log (`logging`).

use crate::browser::folder_name;
use crate::devices::Devices;
use crate::library::{Library, Probe, probe_one};
use crate::theme::motion;
use crate::worker;
use gpui_kit::{
    App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, Global, PromptLevel,
    SharedString, Task,
};
use seer_core::format;
use seer_core::job::{ItemStatus, Outcome, Progress, Stage};
use seer_core::queue::{self, Controls, Queue, Run, Workplace};
use seer_core::reencode;
use seer_core::remux::{self, Edits};
use seer_core::transcode::{Encoder, Recipe};
use seer_core::transfer::{self, Mode};
use seer_core::worker::Target;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub enum JobsEvent {
    /// A job ended. How it went is in [`Jobs::finished`].
    Finished,
}

/// What a job does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Copy,
    Move,
    /// File names only, without changing contents.
    Rename,
    /// Stream names put right in place, this many across the files.
    FixNames {
        names: usize,
    },
    /// Streams left out of the files, this many.
    RemoveStreams {
        streams: usize,
    },
    /// Both at once, as Clean Up does: one rewrite of each file.
    CleanUp {
        names: usize,
        streams: usize,
    },
    /// Videos encoded again to be smaller, each swapped in for its
    /// original.
    Reencode,
}

impl Kind {
    fn transfer(mode: Mode) -> Kind {
        match mode {
            Mode::Copy => Kind::Copy,
            Mode::Move => Kind::Move,
        }
    }

    /// The rewrite that fixes `names` names and leaves out `streams`
    /// streams: named for the one thing it does, when it does only one.
    pub fn rewrite(names: usize, streams: usize) -> Kind {
        match (names, streams) {
            (names, 0) => Kind::FixNames { names },
            (0, streams) => Kind::RemoveStreams { streams },
            (names, streams) => Kind::CleanUp { names, streams },
        }
    }

    /// The copy or move this is, when it is one.
    pub fn mode(self) -> Option<Mode> {
        match self {
            Kind::Copy => Some(Mode::Copy),
            Kind::Move => Some(Mode::Move),
            _ => None,
        }
    }

    /// The labelled button that stops it. Never a circled X.
    pub fn stop_label(self) -> &'static str {
        match self {
            Kind::Copy => "Stop Copy",
            Kind::Move => "Stop Move",
            Kind::Rename => "Stop Rename",
            Kind::FixNames { .. } | Kind::RemoveStreams { .. } | Kind::CleanUp { .. } => {
                "Stop Rewrite"
            }
            Kind::Reencode => "Stop Encode",
        }
    }

    /// Whether it rewrites files in place, and so waits for any other
    /// rewrite to finish first.
    pub fn rewrites(self) -> bool {
        self.mode().is_none()
    }

    /// What its items are called when they are counted.
    pub fn noun(self) -> &'static str {
        match self.mode() {
            Some(_) => "item",
            None => "file",
        }
    }

    /// What it is doing, short enough for the status bar: "Copying 3
    /// items", "Fixing 6 names". Never a file name.
    fn action(self, count: usize) -> String {
        match self {
            Kind::Copy => format!("Copying {}", format::count(count, "item")),
            Kind::Move => format!("Moving {}", format::count(count, "item")),
            Kind::Rename => format!("Renaming {}", format::count(count, "file")),
            Kind::FixNames { names } => format!("Fixing {}", format::count(names, "name")),
            Kind::RemoveStreams { streams } => {
                format!("Removing {}", format::count(streams, "stream"))
            }
            Kind::CleanUp { .. } => format!("Cleaning up {}", format::count(count, "file")),
            Kind::Reencode => format!("Re-encoding {}", format::count(count, "video")),
        }
    }

    /// The title of its block in the activity popover: "Copying 3 items to
    /// Download", "Fixing 6 names in 3 files". `place` is the folder a
    /// transfer goes into.
    fn label(self, count: usize, place: &str) -> String {
        let action = self.action(count);
        match self {
            Kind::Copy | Kind::Move => format!("{action} to {place}"),
            Kind::FixNames { .. } => format!("{action} in {}", format::count(count, "file")),
            Kind::RemoveStreams { .. } if count > 1 => {
                format!("{action} from {}", format::count(count, "file"))
            }
            Kind::Rename | Kind::RemoveStreams { .. } | Kind::CleanUp { .. } | Kind::Reencode => {
                action
            }
        }
    }
}

/// How a job ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ending {
    /// Everything got done.
    Done,
    /// Stopped before the end; nothing failed.
    Stopped,
    /// At least one item did not get done.
    Failed,
}

/// How a job ended, in a sentence: "Copied 4 items to Archive", "“Trip.mkv”
/// not changed", "Stopped after 1 of 3 files". `count` is how many items
/// it had, and `place` the folder a transfer went into, or the name of the
/// first file a rewrite changed.
fn ending(kind: Kind, outcome: &Outcome, count: usize, place: &str) -> (Ending, String) {
    let noun = kind.noun();
    let items = format::count(count, noun);
    if !outcome.failed.is_empty() {
        let failed = outcome.failed.len();
        let summary = match kind.mode() {
            Some(mode) => {
                let verb = match mode {
                    Mode::Copy => "copied",
                    Mode::Move => "moved",
                };
                match (count, outcome.failed.first()) {
                    (1, Some((name, _))) => format!("“{name}” not {verb}"),
                    _ if failed == count => format!("{items} not {verb} to {place}"),
                    _ => format!("{failed} of {items} not {verb} to {place}"),
                }
            }
            None => match (count, outcome.failed.first()) {
                (1, Some((name, _))) => format!("“{name}” not changed"),
                _ if failed == count => format!("{items} not changed"),
                _ => format!("{failed} of {items} not changed"),
            },
        };
        return (Ending::Failed, summary);
    }
    if outcome.cancelled {
        let summary = match (outcome.done, kind.mode()) {
            (0, Some(Mode::Copy)) => "Stopped, nothing copied".to_owned(),
            (0, Some(Mode::Move)) => "Stopped, nothing moved".to_owned(),
            (0, None) => "Stopped, nothing changed".to_owned(),
            (done, _) => format!("Stopped after {done} of {items}"),
        };
        return (Ending::Stopped, summary);
    }
    // Rewrites name the file when there is one, so the line says which.
    let files = match count {
        1 => format!("“{place}”"),
        _ => items.clone(),
    };
    let summary = match kind {
        Kind::Copy => format!("Copied {items} to {place}"),
        Kind::Move => format!("Moved {items} to {place}"),
        Kind::Rename => format!("Renamed {files}"),
        Kind::FixNames { names } => format!("Fixed {} in {files}", format::count(names, "name")),
        Kind::RemoveStreams { streams } => {
            format!("Removed {} from {files}", format::count(streams, "stream"))
        }
        Kind::CleanUp { names, streams } => format!(
            "Fixed {} and removed {} in {files}",
            format::count(names, "name"),
            format::count(streams, "stream")
        ),
        Kind::Reencode => match count {
            1 => format!("Re-encoded {files}"),
            n => format!("Re-encoded {}", format::count(n, "video")),
        },
    };
    (Ending::Done, summary)
}

pub struct Job {
    pub id: usize,
    pub kind: Kind,
    /// "Copying 3 items to Download". Never a file name, so it stays short.
    pub label: SharedString,
    /// "Copying 3 items": the label without where it goes, for the status
    /// bar.
    pub action: SharedString,
    /// The folder a copy or move goes into.
    pub dest: Option<PathBuf>,
    /// The files a rewrite changes in place, in the order of its items.
    pub files: Vec<PathBuf>,
    pub progress: Arc<Progress>,
    /// Waiting for the rewrite before it to finish; nothing has begun.
    pub queued: bool,
    /// How many items it has, and the folder a transfer goes into or the
    /// first file a rewrite changes, for saying how it ended.
    count: usize,
    place: String,
    /// The work itself, until it is begun.
    work: Option<Work>,
    task: Option<Task<()>>,
    /// When the work was begun.
    started: Option<Instant>,
    /// What only a re-encode has.
    encode: Option<Encode>,
}

/// What a re-encode has beyond other jobs.
struct Encode {
    /// Pause, and ending after the file in hand.
    controls: Arc<Controls>,
    /// Bytes its finished files came out smaller by, set as it ends.
    saved: Arc<AtomicU64>,
    /// The worker's run it follows, once found; zero until then.
    run: Arc<AtomicI64>,
    /// How earlier encodes kept to their estimates: what its time left
    /// goes by until its own first file is done.
    pace: queue::Pace,
}

/// What a job does on its background thread.
type Work = Box<dyn FnOnce(&Progress) -> Outcome + Send>;

impl Job {
    /// What the folder a transfer goes into says while it runs: "Copying 4
    /// items here…".
    pub fn arriving(&self) -> String {
        format!("{} here…", self.action)
    }

    /// Whether it can be paused, and told to end after the file in hand:
    /// a re-encode that has begun.
    pub fn pausable(&self) -> bool {
        self.encode.is_some() && !self.queued
    }

    /// Whether it goes on when the app quits: a re-encode that has been
    /// handed to its worker.
    fn outlives_app(&self) -> bool {
        self.pausable()
    }

    /// Held where it is until resumed.
    pub fn paused(&self) -> bool {
        self.encode
            .as_ref()
            .is_some_and(|encode| encode.controls.pause.load(Ordering::Relaxed))
    }

    /// Told to end once the file in hand is done.
    pub fn finishing(&self) -> bool {
        self.encode
            .as_ref()
            .is_some_and(|encode| encode.controls.finish_current.load(Ordering::Relaxed))
    }

    /// About how long is left. A re-encode goes by each file's estimate,
    /// scaled after every file by how long the files done really took;
    /// other jobs by how far they have got in the time they have had.
    /// `None` until enough is done to go by, and while it is paused.
    pub fn time_left(&self) -> Option<Duration> {
        if self.paused() || self.queued {
            return None;
        }
        if let Some(encode) = &self.encode {
            let items = self.progress.items(0, usize::MAX);
            if let Some(left) = queue::time_left(&items, encode.pace, self.finishing()) {
                return Some(left);
            }
        }
        let fraction = f64::from(self.progress.fraction());
        let elapsed = self.started?.elapsed();
        if self.paused() || fraction < TIME_LEFT_FROM || elapsed < TIME_LEFT_AFTER {
            return None;
        }
        Some(elapsed.mul_f64((1. - fraction) / fraction))
    }
}

/// How much of a job must be done, and for how long it must have run,
/// before what is left is worth estimating.
const TIME_LEFT_FROM: f64 = 0.01;
const TIME_LEFT_AFTER: Duration = Duration::from_secs(20);

/// A rewrite that was started: which job, its progress, and the files it
/// took on, in the order of its items.
pub struct Started {
    pub id: usize,
    pub progress: Arc<Progress>,
    pub files: Vec<PathBuf>,
}

/// A job that has ended, kept so its outcome can be read: briefly when it
/// went well, until it is dismissed when it was stopped or something
/// failed.
pub struct Finished {
    pub id: usize,
    pub kind: Kind,
    pub ending: Ending,
    /// What happened, in a sentence: "Copied 4 items to Archive".
    pub summary: SharedString,
    /// Every item and how far it got.
    pub progress: Arc<Progress>,
    /// When it ended.
    pub at: Instant,
    /// Put away with Dismiss in the activity popover.
    pub dismissed: bool,
    /// The re-encode worker's run it tells of, which is noted as seen once
    /// it is dismissed.
    run: Option<i64>,
    /// It ended while Seer was closed, so it stays until it is dismissed,
    /// however it went.
    kept: bool,
}

impl Finished {
    /// Whether the status bar still shows it. Success says so briefly; a
    /// stop or a failure stays until it is dismissed, so someone who looked
    /// away during a long job still finds out.
    fn current(&self) -> bool {
        match self.ending {
            _ if self.dismissed => false,
            _ if self.kept => true,
            Ending::Done => self.at.elapsed() < motion::NOTICE,
            Ending::Stopped | Ending::Failed => true,
        }
    }

    /// Whether it waits for Dismiss rather than going by itself.
    pub fn needs_dismissing(&self) -> bool {
        self.ending != Ending::Done || self.kept
    }

    /// A stop or a failure nobody has dismissed yet.
    fn unresolved(&self) -> bool {
        self.needs_dismissing() && !self.dismissed
    }
}

/// Stops and failures not yet dismissed, beyond the one the status bar is
/// already showing: the cue that keeps them in sight behind a newer job or
/// a newer success.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Unresolved {
    pub failed: usize,
    pub stopped: usize,
}

impl Unresolved {
    pub fn any(self) -> bool {
        self.failed + self.stopped > 0
    }

    /// "1 failed", "2 stopped", "1 failed, 1 stopped".
    pub fn label(self) -> String {
        let parts: Vec<String> = [(self.failed, "failed"), (self.stopped, "stopped")]
            .into_iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}"))
            .collect();
        parts.join(", ")
    }
}

pub struct Jobs {
    running: Vec<Job>,
    /// Ended jobs whose outcome is still shown, oldest first. The latest
    /// one is kept even after its moment has passed, as the receipt Show
    /// Activity reopens.
    finished: Vec<Finished>,
    /// Why the last rewrite of a file left it unchanged, until it is
    /// rewritten again.
    failures: HashMap<PathBuf, SharedString>,
    /// The activity popover is open: nothing in it is taken away meanwhile.
    details_open: bool,
    next_id: usize,
    /// Watchers are being repainted a few times a second while jobs run.
    ticking: bool,
    /// The question asked before quitting is on screen.
    asking_to_quit: bool,
    /// Stop and Quit was chosen: jobs are being stopped, and the app quits
    /// once the last that holds it has ended.
    quitting: bool,
    /// The re-encode queue. `None` when it could not be opened.
    queue: Option<Arc<Queue>>,
    /// Where re-encodes write their new files.
    workplace: Workplace,
    /// A re-encode has been asked for and is being queued.
    queueing: bool,
    /// The person wants the queue worked through: they started or carried
    /// on a re-encode and have not stopped it. What a returning disk
    /// brings back is then taken up without asking.
    carrying_on: bool,
    /// How each encoder's latest files kept to their estimates, read from
    /// the queue at launch and again as each file is done: what Re-encode's
    /// estimates are scaled by ([`Jobs::learned`]).
    paces: HashMap<Encoder, queue::Pace>,
    /// The file the running re-encode had in hand when last looked at, to
    /// read the paces again once it moves on.
    in_hand: Option<(usize, Option<usize>)>,
}

struct GlobalJobs(Entity<Jobs>);
impl Global for GlobalJobs {}

impl EventEmitter<JobsEvent> for Jobs {}

impl Jobs {
    pub fn init(cx: &mut App) {
        let jobs = cx.new(|_| Jobs {
            running: Vec::new(),
            finished: Vec::new(),
            failures: HashMap::new(),
            details_open: false,
            next_id: 0,
            ticking: false,
            asking_to_quit: false,
            quitting: false,
            queue: worker::queue_file().and_then(|file| {
                Queue::open(&file)
                    .inspect_err(|e| log::warn!("re-encode queue: {e:#}"))
                    .ok()
                    .map(Arc::new)
            }),
            workplace: worker::workplace(),
            queueing: false,
            carrying_on: false,
            paces: HashMap::new(),
            in_hand: None,
        });
        jobs.update(cx, |jobs, cx| jobs.read_paces(cx));
        cx.set_global(GlobalJobs(jobs));
    }

    /// What an estimate of how long `encoder` takes is multiplied by to
    /// come out as encodes on this computer have lately been taking: 1
    /// until one has been timed.
    pub fn learned(&self, encoder: Encoder) -> f64 {
        self.paces
            .get(&encoder)
            .and_then(queue::Pace::ratio)
            .unwrap_or(1.)
    }

    /// Reads from the queue how each encoder's latest files kept to their
    /// estimates.
    fn read_paces(&mut self, cx: &mut Context<Self>) {
        let Some(queue) = self.queue.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let paces = cx.background_spawn(async move { queue.paces() }).await;
            this.update(cx, |this, cx| {
                if this.paces != paces {
                    this.paces = paces;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Keeps each running re-encode's files where they are: the worker
    /// follows a file renamed or moved since it was queued, and says so.
    fn follow_moves(&mut self) {
        for job in self.running.iter_mut() {
            follow_moves(job);
        }
    }

    /// The item at `from` was renamed or moved to `to` here in Seer: a
    /// running re-encode's files at or under it are where they are now at
    /// once, in the job and in the queue, rather than when the worker
    /// reaches them (it finds them either way).
    pub fn renamed(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) {
        let mut moved = Vec::new();
        for job in self
            .running
            .iter_mut()
            .filter(|job| job.kind == Kind::Reencode)
        {
            for file in job.files.iter_mut() {
                if let Ok(rest) = file.strip_prefix(from) {
                    let now = match rest.as_os_str().is_empty() {
                        true => to.to_owned(),
                        false => to.join(rest),
                    };
                    moved.push((file.clone(), now.clone()));
                    *file = now;
                }
            }
        }
        if moved.is_empty() {
            return;
        }
        if let Some(queue) = self.queue.clone() {
            cx.background_spawn(async move {
                for (from, to) in moved {
                    if let Err(e) = queue.moved(&from, &to) {
                        log::warn!("re-encode queue: {}: {e:#}", from.display());
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// Reads the paces again once the running re-encode has moved on from
    /// the file it had in hand: that file's time is in the queue by then.
    fn follow_pace(&mut self, cx: &mut Context<Self>) {
        let now = self
            .reencoding()
            .map(|job| (job.id, job.progress.detail().active));
        if now != self.in_hand {
            let moved_on = self.in_hand.is_some();
            self.in_hand = now;
            if moved_on {
                self.read_paces(cx);
            }
        }
    }

    pub fn global(cx: &App) -> Entity<Jobs> {
        cx.global::<GlobalJobs>().0.clone()
    }

    pub fn running(&self) -> &[Job] {
        &self.running
    }

    /// Whether the job `id` is still running.
    pub fn is_running(&self, id: usize) -> bool {
        self.running.iter().any(|job| job.id == id)
    }

    /// The copy or move running into `dir`, if one is: the folder is about
    /// to have what it lacks.
    pub fn incoming(&self, dir: &Path) -> Option<&Job> {
        self.running
            .iter()
            .find(|job| job.dest.as_deref() == Some(dir))
    }

    /// The job rewriting `path`, and how far that file has got in it.
    pub fn rewriting(&self, path: &Path) -> Option<(&Job, ItemStatus)> {
        self.running.iter().find_map(|job| {
            let index = job.files.iter().position(|file| file == path)?;
            let item = job.progress.items(index, 1).into_iter().next()?;
            Some((job, item))
        })
    }

    /// Why the last rewrite of `path` left it as it was, if it did.
    pub fn failure(&self, path: &Path) -> Option<&SharedString> {
        self.failures.get(path)
    }

    /// Ended jobs whose outcome is still shown, oldest first. While the
    /// activity popover is open, everything that was in it stays, except
    /// what was dismissed there, and so does the last receipt.
    pub fn finished(&self) -> impl Iterator<Item = &Finished> {
        let open = self.details_open;
        self.finished
            .iter()
            .filter(move |f| !f.dismissed && (open || f.current()))
    }

    /// Stops and failures still waiting for Dismiss, apart from the latest
    /// thing `finished` shows, which the status bar names itself.
    pub fn unresolved(&self) -> Unresolved {
        let shown = match self.running.is_empty() {
            true => self.finished().last().map(|f| f.id),
            false => None,
        };
        self.finished
            .iter()
            .filter(|f| f.unresolved() && f.ending != Ending::Done && Some(f.id) != shown)
            .fold(Unresolved::default(), |mut sum, f| {
                match f.ending {
                    Ending::Failed => sum.failed += 1,
                    _ => sum.stopped += 1,
                }
                sum
            })
    }

    /// The last ended job, kept after its notice has gone until it is
    /// dismissed: what the status bar's quiet "Recent Activity" entry opens
    /// when nothing newer is showing.
    pub fn receipt(&self) -> Option<&Finished> {
        self.finished.last().filter(|f| !f.dismissed)
    }

    /// Whether the activity popover is open. The status bar's popover
    /// follows this, so a command can open it.
    pub fn details_open(&self) -> bool {
        self.details_open
    }

    /// Whether there is anything for the activity popover to show: a job
    /// running, or an outcome nobody has dismissed, down to the last
    /// receipt after its notice has gone. View › Show Activity is available
    /// exactly when this is true.
    pub fn has_details(&self) -> bool {
        !self.running.is_empty() || self.finished.iter().any(|f| !f.dismissed)
    }

    /// Opens the activity popover from a command (View › Show Activity, or
    /// a sheet sending its job to the background): what is running, then
    /// what ended, down to the last receipt. Returns false, and opens
    /// nothing, when [`Jobs::has_details`] is false.
    pub fn show_details(&mut self, cx: &mut Context<Self>) -> bool {
        let any = self.has_details();
        if any {
            self.details_open = true;
            cx.notify();
        }
        any
    }

    /// The activity popover opened or closed. Closing it lets go of
    /// successes whose moment has passed, all but the last receipt; stops
    /// and failures stay until they are dismissed.
    pub fn set_details_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.details_open = open;
        self.prune();
        cx.notify();
    }

    /// Lets go of outcomes no longer shown, keeping the latest as the
    /// receipt Show Activity reopens. Nothing goes while the popover is
    /// open.
    fn prune(&mut self) {
        if self.details_open {
            return;
        }
        let last = self.finished.last().map(|f| f.id);
        self.finished
            .retain(|f| f.current() || (Some(f.id) == last && !f.dismissed));
    }

    /// Puts away the outcome of an ended job.
    pub fn dismiss(&mut self, id: usize, cx: &mut Context<Self>) {
        if let Some(finished) = self.finished.iter_mut().find(|f| f.id == id) {
            finished.dismissed = true;
            if let Some(run) = finished.run {
                self.saw(run, cx);
            }
        }
        // With nothing left to show, the trigger and its popover go, and
        // the popover can no longer say it closed.
        if self.running.is_empty() && self.finished().next().is_none() {
            self.details_open = false;
        }
        self.prune();
        cx.notify();
    }

    /// The re-encode that is running or waiting its turn, if one is.
    pub fn reencoding(&self) -> Option<&Job> {
        self.running.iter().find(|job| job.kind == Kind::Reencode)
    }

    /// Whether a re-encode can be started: the queue is there, and none is
    /// running or being queued.
    pub fn can_reencode(&self) -> bool {
        self.queue.is_some() && !self.queueing && self.reencoding().is_none()
    }

    /// Where re-encodes write their new files, and how much of that disk
    /// they leave alone.
    pub fn workplace(&self) -> &Workplace {
        &self.workplace
    }

    /// Holds a re-encode where it is, or lets it go on.
    pub fn set_paused(&mut self, id: usize, paused: bool, cx: &mut Context<Self>) {
        if let Some(encode) = self.encode_of(id) {
            encode.controls.pause.store(paused, Ordering::Relaxed);
            log::info!("job {id}: {}", if paused { "paused" } else { "resumed" });
            cx.notify();
        }
    }

    /// Tells a re-encode to end once the file in hand is done, or takes
    /// that back.
    pub fn set_finishing(&mut self, id: usize, finishing: bool, cx: &mut Context<Self>) {
        if let Some(encode) = self.encode_of(id) {
            encode
                .controls
                .finish_current
                .store(finishing, Ordering::Relaxed);
            cx.notify();
        }
    }

    fn encode_of(&self, id: usize) -> Option<&Encode> {
        self.running
            .iter()
            .find(|job| job.id == id)
            .and_then(|job| job.encode.as_ref())
    }

    /// Queues `files` to be re-encoded, each as its recipe says, and
    /// starts working through the queue in the background. Files another
    /// job is rewriting are left out. Nothing happens while a re-encode
    /// is already running ([`Jobs::can_reencode`]).
    pub fn reencode(&mut self, files: Vec<(PathBuf, Recipe)>, cx: &mut Context<Self>) {
        let files: Vec<(PathBuf, Recipe)> = files
            .into_iter()
            .filter(|(path, _)| self.rewriting(path).is_none())
            .collect();
        if files.is_empty() {
            return;
        }
        for (path, _) in &files {
            self.failures.remove(path);
        }
        self.carry_on(files, cx);
    }

    /// Works through what the re-encode queue holds from before: files a
    /// quit, a crash or an absent disk left unfinished.
    pub fn carry_on_reencoding(&mut self, cx: &mut Context<Self>) {
        self.carry_on(Vec::new(), cx);
    }

    /// A disk was mounted. Files of its that the queue was holding are
    /// taken up again, when the person has asked for the queue to be
    /// worked through.
    pub fn disk_arrived(&mut self, cx: &mut Context<Self>) {
        if self.carrying_on {
            self.carry_on(Vec::new(), cx);
        }
    }

    /// Adds `files` to the queue and starts a job over everything in it
    /// that is unfinished and whose disk is here.
    fn carry_on(&mut self, files: Vec<(PathBuf, Recipe)>, cx: &mut Context<Self>) {
        let Some(queue) = self.queue.clone() else {
            return;
        };
        if !self.can_reencode() || self.quitting {
            return;
        }
        self.queueing = true;
        self.carrying_on = true;
        cx.notify();
        let cache = Library::global(cx).read(cx).cache();
        cx.spawn(async move |this, cx| {
            let found = queue.clone();
            let (paths, pace) = cx
                .background_spawn(async move {
                    for (path, recipe) in &files {
                        if let Err(e) = found.add(path, recipe) {
                            log::warn!("re-encode queue: {}: {e:#}", path.display());
                        }
                    }
                    let mut entries = found.unfinished().unwrap_or_default();
                    // Each file's estimate, for the time left, worked out
                    // once from what is known of it (Re-encode has just
                    // read it, so it comes from the cache).
                    for entry in entries.iter().filter(|entry| entry.estimate.is_none()) {
                        let Some(path) = entry.location() else {
                            continue;
                        };
                        let Probe::Ready(info) = probe_one(&path, cache.as_deref()) else {
                            continue;
                        };
                        if let Some(seconds) = reencode::encode_seconds(&info, &entry.recipe)
                            && let Err(e) = found.set_estimate(entry.id, seconds)
                        {
                            log::warn!("re-encode queue: {}: {e:#}", path.display());
                        }
                    }
                    // A file whose disk is away has nothing to be done to
                    // it; a job of nothing else would only say so.
                    if entries.iter().all(|entry| entry.location().is_none()) {
                        entries.clear();
                    }
                    // Until its own first file is done, the run goes by
                    // how the encoder of its first file has been doing.
                    let pace = entries
                        .first()
                        .and_then(|entry| found.paces().remove(&entry.recipe.encoder))
                        .unwrap_or_default();
                    // Where each file is, in the order the worker takes them.
                    let paths: Vec<PathBuf> = entries
                        .into_iter()
                        .map(|entry| entry.location().unwrap_or_else(|| entry.path.clone()))
                        .collect();
                    (paths, pace)
                })
                .await;
            this.update(cx, |this, cx| {
                this.queueing = false;
                if !paths.is_empty() && !this.quitting {
                    this.start_reencode(queue, paths, None, pace, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Starts the job that follows a re-encode of `paths`: a worker it
    /// starts, once the job's turn comes, or the worker's run `found`
    /// going at launch.
    fn start_reencode(
        &mut self,
        queue: Arc<Queue>,
        paths: Vec<PathBuf>,
        found: Option<&Run>,
        pace: queue::Pace,
        cx: &mut Context<Self>,
    ) {
        let first = folder_name(&paths[0]);
        let progress = Arc::new(Progress::default());
        progress.list(&paths);
        let controls = Arc::new(Controls::default());
        if let Some(run) = found {
            if let Some(snapshot) = &run.progress {
                progress.restore(snapshot);
            }
            // As the person left it.
            controls.pause.store(run.asked.pause, Ordering::Relaxed);
            controls
                .finish_current
                .store(run.asked.finish, Ordering::Relaxed);
            if run.asked.stop {
                progress.cancel();
            }
        }
        let saved = Arc::new(AtomicU64::new(0));
        let followed_run = Arc::new(AtomicI64::new(0));
        let found = found.map(|run| run.id);
        let work = {
            let (controls, saved, followed_run) =
                (controls.clone(), saved.clone(), followed_run.clone());
            move |progress: &Progress| {
                let mut ask = None;
                let target = match found {
                    Some(run) => Target::Run(run),
                    None => {
                        let after = queue.latest_run().ok().flatten().map(|run| run.id);
                        match worker::start(&queue) {
                            Ok(asked) => ask = Some(asked),
                            Err(e) => {
                                log::error!("re-encode worker: {e}");
                                return Outcome {
                                    failed: vec![(
                                        "The re-encode".to_owned(),
                                        format!("Seer’s encoder didn’t start: {e}"),
                                    )],
                                    ..Outcome::default()
                                };
                            }
                        }
                        Target::After(after)
                    }
                };
                let followed = seer_core::worker::follow(
                    &queue,
                    &worker::lock_file(),
                    target,
                    progress,
                    &controls,
                    seer_core::worker::EVERY,
                    seer_core::worker::START_WAIT,
                );
                saved.store(followed.saved, Ordering::Relaxed);
                followed_run.store(followed.run.unwrap_or(0), Ordering::Relaxed);
                // Followed a run already going (one the system started)
                // that the person then stopped: the ask it was followed for
                // would begin the encode again.
                let stopped =
                    progress.cancelled() || controls.finish_current.load(Ordering::Relaxed);
                if let (Some(ask), Some(run), true) = (ask, followed.run, stopped) {
                    let before = queue
                        .run(run)
                        .ok()
                        .flatten()
                        .is_some_and(|run| run.ask < ask);
                    if before && let Err(e) = queue.withdraw(ask) {
                        log::warn!("re-encode queue: {e:#}");
                    }
                }
                followed.outcome
            }
        };
        let id = self.start(
            Kind::Reencode,
            paths.len(),
            first,
            None,
            paths,
            progress,
            Box::new(work),
            cx,
        );
        if let Some(job) = self.running.iter_mut().find(|job| job.id == id) {
            job.encode = Some(Encode {
                controls,
                saved,
                run: followed_run,
                pace,
            });
        }
    }

    /// Stops a job. A transfer ends within a moment, once the device lets
    /// go; a rewrite puts the file in hand back as it was.
    pub fn cancel(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(job) = self.running.iter().find(|job| job.id == id) else {
            return;
        };
        if job.kind == Kind::Reencode && !self.quitting {
            // Stopped by hand: a disk coming back does not start it again.
            self.carrying_on = false;
        }
        let Some(job) = self.running.iter().find(|job| job.id == id) else {
            return;
        };
        job.progress.cancel();
        if job.queued {
            // Nothing was begun, so it ends here.
            let outcome = Outcome {
                cancelled: true,
                ..Outcome::default()
            };
            self.complete(id, outcome, cx);
        }
        cx.notify();
    }

    /// Copies or moves `sources` into `dest` in the background.
    pub fn transfer(
        &mut self,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        mode: Mode,
        cx: &mut Context<Self>,
    ) {
        if sources.is_empty() {
            return;
        }
        let kind = Kind::transfer(mode);
        let count = sources.len();
        let place = folder_name(&dest);
        let target = dest.clone();
        let work = move |progress: &Progress| transfer::run(&sources, &target, mode, progress);
        let progress = Arc::new(Progress::default());
        self.start(
            kind,
            count,
            place,
            Some(dest),
            Vec::new(),
            progress,
            Box::new(work),
            cx,
        );
    }

    /// Rewrites each file in place with its edits, one after another, in
    /// the background. Files another job is rewriting, and files with
    /// nothing to change, are left out; `None` when that leaves nothing.
    pub fn rewrite(
        &mut self,
        kind: Kind,
        files: Vec<(PathBuf, Edits)>,
        cx: &mut Context<Self>,
    ) -> Option<Started> {
        let files: Vec<(PathBuf, Edits)> = files
            .into_iter()
            .filter(|(path, edits)| !edits.is_empty() && self.rewriting(path).is_none())
            .collect();
        if files.is_empty() {
            return None;
        }
        let paths: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
        for path in &paths {
            // A new attempt; the last one's failure no longer says how it stands.
            self.failures.remove(path);
        }
        let first = folder_name(&paths[0]);
        // Listed now, so a rewrite waiting its turn already shows its files.
        let progress = Arc::new(Progress::default());
        progress.list(&paths);
        let work = move |progress: &Progress| remux::rewrite_all(&files, progress);
        let id = self.start(
            kind,
            paths.len(),
            first,
            None,
            paths.clone(),
            progress.clone(),
            Box::new(work),
            cx,
        );
        Some(Started {
            id,
            progress,
            files: paths,
        })
    }

    /// Adds a job of `kind` with `count` items, and runs `work` on a
    /// background thread now, or once the rewrite before it has finished.
    /// `place` is the folder a transfer goes into, or the first file a
    /// rewrite changes.
    #[allow(clippy::too_many_arguments)]
    fn start(
        &mut self,
        kind: Kind,
        count: usize,
        place: String,
        dest: Option<PathBuf>,
        files: Vec<PathBuf>,
        progress: Arc<Progress>,
        work: Work,
        cx: &mut Context<Self>,
    ) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        let queued = kind.rewrites() && self.running.iter().any(|job| job.kind.rewrites());
        let label: SharedString = kind.label(count, &place).into();
        log::info!(
            "job {id}: {label}{}",
            if queued {
                ", after the rewrite before it"
            } else {
                ""
            }
        );
        self.running.push(Job {
            id,
            kind,
            label,
            action: kind.action(count).into(),
            dest,
            files,
            progress,
            queued,
            count,
            place,
            work: Some(work),
            task: None,
            started: None,
            encode: None,
        });
        if !queued {
            self.launch(id, cx);
        }
        self.tick(cx);
        cx.notify();
        id
    }

    /// Begins the work of job `id` on a background thread.
    fn launch(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(job) = self.running.iter_mut().find(|job| job.id == id) else {
            return;
        };
        let Some(work) = job.work.take() else {
            return;
        };
        job.queued = false;
        job.started = Some(Instant::now());
        let progress = job.progress.clone();
        // A rewrite here waits for the re-encode worker's run, which may
        // have been started by the system, not by this app.
        let turn = (job.kind.rewrites() && job.kind != Kind::Reencode).then(worker::turn_file);
        job.task = Some(cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let _turn = match turn {
                        Some(turn) => match take_turn(&turn, &progress) {
                            Some(lock) => lock,
                            None => {
                                return Outcome {
                                    cancelled: true,
                                    ..Outcome::default()
                                };
                            }
                        },
                        None => None,
                    };
                    work(&progress)
                })
                .await;
            this.update(cx, |this, cx| this.complete(id, outcome, cx))
                .ok();
        }));
    }

    /// Job `id` has ended with `outcome`: keeps how it went, starts the
    /// next rewrite waiting its turn, and quits once the last job has
    /// stopped after Stop and Quit.
    fn complete(&mut self, id: usize, outcome: Outcome, cx: &mut Context<Self>) {
        let Some(at) = self.running.iter().position(|job| job.id == id) else {
            return;
        };
        let mut job = self.running.remove(at);
        // This may be the task now ending; let it finish rather than drop it.
        if let Some(task) = job.task.take() {
            task.detach();
        }
        follow_moves(&mut job);
        self.settle(job.kind, &job.files, &outcome, &job.progress, cx);
        let (ending, mut summary) = ending(job.kind, &outcome, job.count, &job.place);
        // What a re-encode is for, whether or not all of it got done.
        let saved = job
            .encode
            .as_ref()
            .map_or(0, |encode| encode.saved.load(Ordering::Relaxed));
        if saved > 0 {
            summary = format!("{summary}, saved {}", format::size(saved));
        }
        log::info!("job {id}: {summary}");
        for (name, reason) in &outcome.failed {
            log::warn!("job {id}: “{name}”: {reason}");
        }
        self.finish(id, job.kind, ending, summary, job.progress.clone(), cx);
        // Seen as it ended, so not told of again at the next launch.
        let run = job
            .encode
            .as_ref()
            .map(|encode| encode.run.load(Ordering::Relaxed));
        if let Some(run) = run.filter(|run| *run > 0) {
            self.saw(run, cx);
        }
        if job.kind.rewrites() && !self.quitting {
            let next = self.running.iter().find(|job| job.queued).map(|job| job.id);
            if let Some(next) = next {
                self.launch(next, cx);
            }
        }
        if job.encode.is_some() {
            self.read_paces(cx);
        }
        cx.emit(JobsEvent::Finished);
        if self.quitting && self.holding_quit() == 0 {
            log::info!("quit: every job has stopped");
            cx.quit();
        }
        cx.notify();
    }

    /// How many running jobs a quit would cut off: every one but a
    /// re-encode its worker is doing, which goes on without the app.
    fn holding_quit(&self) -> usize {
        self.running
            .iter()
            .filter(|job| !job.outlives_app())
            .count()
    }

    /// Notes in the queue that the person has seen how run `run` ended.
    fn saw(&self, run: i64, cx: &mut Context<Self>) {
        let Some(queue) = self.queue.clone() else {
            return;
        };
        cx.background_spawn(async move {
            if let Err(e) = queue.saw(run) {
                log::warn!("re-encode queue: {e:#}");
            }
        })
        .detach();
    }

    /// Stops every job and quits once they have all ended, so a file being
    /// rewritten is put back as it was rather than cut off. A job that
    /// does not stop in time is left behind.
    fn stop_and_quit(&mut self, cx: &mut Context<Self>) {
        self.quitting = true;
        log::info!(
            "quit: stopping {}",
            format::count(self.holding_quit(), "job")
        );
        let ids: Vec<usize> = self
            .running
            .iter()
            .filter(|job| !job.outlives_app())
            .map(|job| job.id)
            .collect();
        // A job waiting its turn ends at once; the last to end quits
        // (`complete`).
        for id in ids {
            self.cancel(id, cx);
        }
        if self.holding_quit() == 0 {
            return;
        }
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(QUIT_WAIT).await;
            log::warn!("quit: jobs did not stop within {QUIT_WAIT:?}; quitting anyway");
            cx.update(|cx| cx.quit());
        })
        .detach();
    }

    /// The app is quitting without having asked (the system is logging
    /// out, say). Stops every job and removes the partial copy of each file
    /// being rewritten, so nothing half-written is left beside it.
    pub fn abandon(&mut self) {
        for job in &self.running {
            // A re-encode its worker is doing goes on: stopping the job
            // here would ask the worker to stop.
            if job.outlives_app() {
                continue;
            }
            job.progress.cancel();
            // A re-encode's files are in its queue, which knows what to
            // do with each when the app is next opened; removing one here
            // could take the only copy of a file whose original is
            // already in the Trash.
            if !job.kind.rewrites() || job.queued || job.kind == Kind::Reencode {
                continue;
            }
            let items = job.progress.items(0, job.files.len());
            for (path, item) in job.files.iter().zip(items) {
                if item.stage == Stage::Active {
                    std::fs::remove_file(remux::partial_path(path)).ok();
                }
            }
        }
        if self.holding_quit() > 0 {
            log::warn!(
                "quit: {} left unfinished",
                format::count(self.holding_quit(), "job")
            );
        }
    }

    /// What a job that just ended changes elsewhere: rewritten files are
    /// new, so what was known about the old ones goes, and each failure is
    /// kept beside its file; a finished move empties the clipboard, since
    /// those items are no longer where they were copied from.
    fn settle(
        &mut self,
        kind: Kind,
        files: &[PathBuf],
        outcome: &Outcome,
        progress: &Progress,
        cx: &mut Context<Self>,
    ) {
        if kind == Kind::Move && outcome.failed.is_empty() && !outcome.cancelled {
            Devices::global(cx).update(cx, |devices, _| devices.clear_clipboard());
        }
        let items = progress.items(0, files.len());
        let library = Library::global(cx);
        for (path, item) in files.iter().zip(items) {
            match item.stage {
                Stage::Done => library.update(cx, |library, cx| library.forget(path, cx)),
                Stage::Failed(reason) => {
                    self.failures.insert(path.clone(), reason.into());
                }
                _ => {}
            }
        }
    }

    /// Keeps the outcome of a job that just ended, and lets it go once it
    /// has been shown for long enough.
    fn finish(
        &mut self,
        id: usize,
        kind: Kind,
        ending: Ending,
        summary: String,
        progress: Arc<Progress>,
        cx: &mut Context<Self>,
    ) {
        self.prune();
        self.finished.push(Finished {
            id,
            kind,
            ending,
            summary: summary.into(),
            progress,
            at: Instant::now(),
            dismissed: false,
            run: None,
            kept: false,
        });
        if ending == Ending::Done {
            // Let the notice go once it has been read.
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(motion::NOTICE).await;
                this.update(cx, |this, cx| {
                    this.prune();
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
    }

    /// Repaints whatever shows jobs a few times a second while any run,
    /// rather than on every frame.
    fn tick(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.ticking, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let running = this.update(cx, |this, cx| {
                    this.follow_pace(cx);
                    this.follow_moves();
                    cx.notify();
                    this.ticking = !this.running.is_empty();
                    this.ticking
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }
}

/// Takes up in `job`'s files where its items say they are now.
fn follow_moves(job: &mut Job) {
    if job.kind != Kind::Reencode {
        return;
    }
    let items = job.progress.items(0, job.files.len());
    for (file, item) in job.files.iter_mut().zip(items) {
        if let Some(now) = item.moved_to
            && *file != now
        {
            *file = now;
        }
    }
}

/// Takes the rewrite turn at `turn` for a rewrite, waiting while the
/// re-encode worker has it; `None` if the rewrite is stopped meanwhile.
/// A turn that can't be taken at all (no place for it) is gone without.
fn take_turn(turn: &Path, progress: &Progress) -> Option<Option<seer_core::worker::Lock>> {
    loop {
        match seer_core::worker::Lock::take(turn) {
            Ok(Some(lock)) => return Some(Some(lock)),
            Ok(None) => {}
            Err(e) => {
                log::warn!("rewrite turn: {e}");
                return Some(None);
            }
        }
        if progress.cancelled() {
            return None;
        }
        std::thread::sleep(TURN_EVERY);
    }
}

/// How often a rewrite waiting for the re-encode worker looks again.
const TURN_EVERY: Duration = Duration::from_millis(250);

/// How often running jobs are redrawn.
const TICK: Duration = Duration::from_millis(100);
/// How long a launch waits for a worker that has just started to write
/// its run down.
const STARTING: Duration = Duration::from_secs(5);
/// How often Seer looks for a re-encode the system started.
const WATCH_EVERY: Duration = Duration::from_secs(2);
/// How long Stop and Quit waits for jobs to stop before quitting anyway.
const QUIT_WAIT: Duration = Duration::from_secs(10);

/// Quits, asking first when jobs are running: they are stopped, and a file
/// being rewritten is put back as it was, before the app goes. Quit and
/// closing the window both come here.
pub fn request_quit(cx: &mut App) {
    let jobs = Jobs::global(cx);
    let (running, asking, quitting) = {
        let jobs = jobs.read(cx);
        (jobs.holding_quit(), jobs.asking_to_quit, jobs.quitting)
    };
    if asking || quitting {
        return;
    }
    if running == 0 {
        match jobs.read(cx).reencoding() {
            Some(_) => log::info!("quit; the re-encode goes on"),
            None => log::info!("quit"),
        }
        cx.quit();
        return;
    }
    let message = match running {
        1 => "Quit while a job is running?".to_owned(),
        n => format!("Quit while {n} jobs are running?"),
    };
    let detail = "Seer stops them first. A file being rewritten is left as it was, \
                  and items not yet copied or moved stay where they are.";
    let window = cx
        .active_window()
        .or_else(|| cx.windows().into_iter().next());
    let answer = window.and_then(|window| {
        window
            .update(cx, |_, window, cx| {
                window.prompt(
                    PromptLevel::Warning,
                    &message,
                    Some(detail),
                    &["Stop and Quit", "Cancel"],
                    cx,
                )
            })
            .ok()
    });
    let Some(answer) = answer else {
        // No window to ask in: stop them and go.
        jobs.update(cx, |jobs, cx| jobs.stop_and_quit(cx));
        return;
    };
    jobs.update(cx, |jobs, _| jobs.asking_to_quit = true);
    cx.spawn(async move |cx| {
        let stop = answer.await == Ok(0);
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                jobs.asking_to_quit = false;
                if stop {
                    jobs.stop_and_quit(cx);
                }
            })
        });
    })
    .detach();
}

/// At launch: follows the re-encode its worker is still doing, as it was
/// left; says how one that ended while Seer was closed went, until that
/// is dismissed; and when the queue holds files nothing is doing (a crash,
/// a logout, a disk that was away), asks whether to carry on with them. A
/// file that was being encoded starts again; one already encoded is only
/// brought back and swapped in.
pub fn take_up_at_launch(cx: &mut App) {
    let jobs = Jobs::global(cx);
    let Some(queue) = jobs.read(cx).queue.clone() else {
        return;
    };
    cx.spawn(async move |cx| {
        take_up(jobs.clone(), queue.clone(), cx).await;
        watch(jobs, queue, cx).await;
    })
    .detach();
}

async fn take_up(jobs: Entity<Jobs>, queue: Arc<Queue>, cx: &mut AsyncApp) {
    let reader = queue.clone();
    let (going, latest, waiting, pace) = cx
        .background_spawn(async move {
            // An agent an earlier build registered is put right first:
            // the system starts it at login and as disks come back.
            worker::refresh_agent();
            let lock = worker::lock_file();
            let going = match seer_core::worker::end_interrupted(&reader, &lock) {
                Ok(idle) => !idle,
                Err(e) => {
                    log::warn!("re-encode queue: {e:#}");
                    false
                }
            };
            let latest_run = || {
                reader.latest_run().unwrap_or_else(|e| {
                    log::warn!("re-encode queue: {e:#}");
                    None
                })
            };
            // A worker that has just started writes its run down a
            // moment after it takes the lock.
            let mut latest = latest_run();
            let waited = Instant::now();
            while going
                && latest.as_ref().is_none_or(|run| run.ended.is_some())
                && waited.elapsed() < STARTING
                && seer_core::worker::running(&lock)
            {
                std::thread::sleep(Duration::from_millis(100));
                latest = latest_run();
            }
            let unfinished = reader.unfinished().unwrap_or_default();
            let pace = unfinished
                .first()
                .and_then(|entry| reader.paces().remove(&entry.recipe.encoder))
                .unwrap_or_default();
            (going, latest, unfinished.len(), pace)
        })
        .await;
    let Some(latest) = latest.filter(|run| !going || run.ended.is_none()) else {
        // A worker that is running has the queue in hand.
        if !going {
            offer_to_carry_on(waiting, queue, cx).await;
        }
        return;
    };
    if latest.ended.is_none() {
        // Going, since one cut off has just been ended.
        if going && !latest.files.is_empty() {
            log::info!("re-encode: following run {} from before", latest.id);
            cx.update(|cx| {
                jobs.update(cx, |jobs, cx| {
                    jobs.carrying_on = true;
                    let files = latest.files.clone();
                    jobs.start_reencode(queue, files, Some(&latest), pace, cx);
                })
            });
        }
        return;
    }
    let carry_on = cx.update(|cx| {
        jobs.update(cx, |jobs, cx| match latest.seen {
            true => false,
            false => jobs.tell_of(&latest, cx),
        })
    });
    // A receipt that stopped short offers Carry On itself.
    if !carry_on {
        offer_to_carry_on(waiting, queue, cx).await;
    }
}

/// While Seer is open, follows a re-encode the system started (a disk it
/// waited for came back, a worker that crashed was started again) when
/// none is being followed, as one found going at launch.
async fn watch(jobs: Entity<Jobs>, queue: Arc<Queue>, cx: &mut AsyncApp) {
    loop {
        cx.background_executor().timer(WATCH_EVERY).await;
        let idle = cx.update(|cx| {
            let jobs = jobs.read(cx);
            jobs.can_reencode() && !jobs.quitting
        });
        if !idle {
            continue;
        }
        let reader = queue.clone();
        let found = cx
            .background_spawn(async move {
                // Put right once a worker that was running at launch ends.
                worker::refresh_agent();
                let run = reader.latest_run().ok().flatten()?;
                let going = run.ended.is_none() && !run.files.is_empty();
                if !going || !seer_core::worker::running(&worker::lock_file()) {
                    return None;
                }
                let pace = reader
                    .unfinished()
                    .unwrap_or_default()
                    .first()
                    .and_then(|entry| reader.paces().remove(&entry.recipe.encoder))
                    .unwrap_or_default();
                Some((run, pace))
            })
            .await;
        let Some((run, pace)) = found else {
            continue;
        };
        let queue = queue.clone();
        cx.update(|cx| {
            jobs.update(cx, |jobs, cx| {
                if jobs.can_reencode() && !jobs.quitting {
                    log::info!("re-encode: following run {}, started by the system", run.id);
                    jobs.carrying_on = true;
                    let files = run.files.clone();
                    jobs.start_reencode(queue, files, Some(&run), pace, cx);
                }
            })
        });
    }
}

impl Jobs {
    /// Keeps how `run`, which ended while Seer was closed, went, until it
    /// is dismissed. Says whether it offers to carry on with what it left.
    fn tell_of(&mut self, run: &Run, cx: &mut Context<Self>) -> bool {
        let Some(first) = run.files.first() else {
            return false;
        };
        let outcome = run.outcome.clone().unwrap_or_default();
        let count = run.files.len();
        let (ending, mut summary) = ending(Kind::Reencode, &outcome, count, &folder_name(first));
        if run.saved > 0 {
            summary = format!("{summary}, saved {}", format::size(run.saved));
        }
        log::info!(
            "re-encode: run {} ended while Seer was closed: {summary}",
            run.id
        );
        let progress = Arc::new(Progress::default());
        if let Some(snapshot) = &run.progress {
            progress.restore(snapshot);
        }
        let id = self.next_id;
        self.next_id += 1;
        self.finished.push(Finished {
            id,
            kind: Kind::Reencode,
            ending,
            summary: summary.into(),
            progress,
            at: Instant::now(),
            dismissed: false,
            run: Some(run.id),
            kept: true,
        });
        cx.notify();
        ending != Ending::Done
    }
}

/// When the re-encode queue holds `waiting` files nothing is doing, asks
/// whether to carry on with them.
async fn offer_to_carry_on(waiting: usize, queue: Arc<Queue>, cx: &mut AsyncApp) {
    if waiting == 0 {
        return;
    }
    let message = match waiting {
        1 => "Carry on re-encoding 1 video?".to_owned(),
        n => format!("Carry on re-encoding {n} videos?"),
    };
    let detail = "The last re-encode stopped before it finished. Nothing is lost: an \
                  encode that was cut short starts again, and a finished one is only \
                  put in place. Not Now keeps them for the next re-encode.";
    let answer = cx.update(|cx| {
        let window = cx
            .active_window()
            .or_else(|| cx.windows().into_iter().next())?;
        window
            .update(cx, |_, window, cx| {
                window.prompt(
                    PromptLevel::Info,
                    &message,
                    Some(detail),
                    &["Carry On", "Not Now", "Remove from Queue"],
                    cx,
                )
            })
            .ok()
    });
    let Some(answer) = answer else {
        return;
    };
    match answer.await {
        Ok(0) => cx.update(|cx| {
            Jobs::global(cx).update(cx, |jobs, cx| jobs.carry_on_reencoding(cx));
        }),
        Ok(2) => {
            cx.background_spawn(async move {
                // Held throughout, so no worker takes up what is removed.
                match seer_core::worker::Lock::take(&worker::lock_file()) {
                    Ok(Some(_lock)) => {
                        log::info!("re-encode queue: {waiting} removed at launch");
                        for entry in queue.unfinished().unwrap_or_default() {
                            queue.forget(entry.id).ok();
                        }
                    }
                    Ok(None) => log::warn!("re-encode queue: a worker is running; nothing removed"),
                    Err(e) => log::warn!("re-encode queue: {e}"),
                }
            })
            .await;
        }
        _ => {}
    }
}

/// Whether the window may close now. It is the app's only window, so
/// closing it quits: while jobs run, that asks first instead.
pub fn window_may_close(cx: &mut App) -> bool {
    let jobs = Jobs::global(cx);
    let jobs = jobs.read(cx);
    if jobs.quitting || jobs.holding_quit() == 0 {
        return true;
    }
    cx.defer(request_quit);
    false
}

#[cfg(test)]
mod tests {
    use super::{Ending, Kind, Unresolved, ending};
    use seer_core::job::Outcome;

    #[test]
    fn unresolved_jobs_are_counted_by_how_they_ended() {
        let cue = |failed, stopped| Unresolved { failed, stopped };
        assert!(!cue(0, 0).any());
        assert_eq!(cue(1, 0).label(), "1 failed");
        assert_eq!(cue(0, 2).label(), "2 stopped");
        assert_eq!(cue(1, 1).label(), "1 failed, 1 stopped");
    }

    fn outcome(done: usize, failed: &[&str], cancelled: bool) -> Outcome {
        Outcome {
            done,
            failed: failed
                .iter()
                .map(|name| (name.to_string(), "reason".to_owned()))
                .collect(),
            cancelled,
        }
    }

    #[test]
    fn every_kind_of_job_says_how_it_ended() {
        let fix = Kind::FixNames { names: 6 };
        let said = |kind, outcome: Outcome, count, place| ending(kind, &outcome, count, place);
        assert_eq!(
            said(Kind::Copy, outcome(4, &[], false), 4, "Archive"),
            (Ending::Done, "Copied 4 items to Archive".to_owned())
        );
        assert_eq!(
            said(fix, outcome(3, &[], false), 3, "A.mkv"),
            (Ending::Done, "Fixed 6 names in 3 files".to_owned())
        );
        assert_eq!(
            said(
                Kind::RemoveStreams { streams: 2 },
                outcome(1, &[], false),
                1,
                "Trip.mkv"
            ),
            (Ending::Done, "Removed 2 streams from “Trip.mkv”".to_owned())
        );
        let both = Kind::rewrite(6, 9);
        assert_eq!(
            both,
            Kind::CleanUp {
                names: 6,
                streams: 9
            }
        );
        assert_eq!(Kind::rewrite(6, 0), fix);
        assert_eq!(Kind::rewrite(0, 2), Kind::RemoveStreams { streams: 2 });
        assert_eq!(
            said(both, outcome(3, &[], false), 3, "A.mkv"),
            (
                Ending::Done,
                "Fixed 6 names and removed 9 streams in 3 files".to_owned()
            )
        );
        assert_eq!(both.label(3, ""), "Cleaning up 3 files");
        assert_eq!(Kind::Reencode.label(15, ""), "Re-encoding 15 videos");
        assert_eq!(Kind::Reencode.stop_label(), "Stop Encode");
        assert!(Kind::Reencode.rewrites());
        assert_eq!(
            said(Kind::Reencode, outcome(15, &[], false), 15, "A.mkv"),
            (Ending::Done, "Re-encoded 15 videos".to_owned())
        );
        assert_eq!(
            said(Kind::Reencode, outcome(1, &[], false), 1, "A.mkv"),
            (Ending::Done, "Re-encoded “A.mkv”".to_owned())
        );
        assert_eq!(
            said(Kind::Reencode, outcome(1, &[], true), 3, "A.mkv"),
            (Ending::Stopped, "Stopped after 1 of 3 files".to_owned())
        );
        assert_eq!(
            said(fix, outcome(0, &["Trip.mkv"], false), 1, "Trip.mkv"),
            (Ending::Failed, "“Trip.mkv” not changed".to_owned())
        );
        assert_eq!(
            said(fix, outcome(1, &["A.mkv", "B.mkv"], false), 3, "A.mkv"),
            (Ending::Failed, "2 of 3 files not changed".to_owned())
        );
        assert_eq!(
            said(Kind::Move, outcome(0, &["A", "B"], false), 2, "Archive"),
            (Ending::Failed, "2 items not moved to Archive".to_owned())
        );
        assert_eq!(
            said(fix, outcome(1, &[], true), 3, "A.mkv"),
            (Ending::Stopped, "Stopped after 1 of 3 files".to_owned())
        );
        assert_eq!(
            said(fix, outcome(0, &[], true), 3, "A.mkv"),
            (Ending::Stopped, "Stopped, nothing changed".to_owned())
        );
    }

    #[test]
    fn a_job_is_labelled_without_file_names() {
        assert_eq!(
            Kind::Copy.label(3, "Download"),
            "Copying 3 items to Download"
        );
        assert_eq!(
            Kind::FixNames { names: 6 }.label(3, ""),
            "Fixing 6 names in 3 files"
        );
        assert_eq!(
            Kind::RemoveStreams { streams: 2 }.label(1, ""),
            "Removing 2 streams"
        );
    }
}
