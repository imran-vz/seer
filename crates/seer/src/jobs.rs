//! Long work that runs on its own while the app stays in use: copies and
//! moves, and rewrites of files in place (stream names put right, streams
//! left out). Every kind is started the same way, reports through one
//! [`Progress`], is stopped with one flag and ends the same way, so the
//! status bar, the activity popover and View › Show Activity show them all
//! alike. A sheet or a pane that starts a job only shows it; closing the
//! view leaves the job running. Views observe this entity and repaint.
//!
//! A file is in at most one rewrite at a time: a job is not started on a
//! file another is rewriting ([`Jobs::rewriting`]).

use crate::browser::folder_name;
use crate::devices::Devices;
use crate::library::Library;
use crate::theme::motion;
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global, SharedString, Task};
use seer_core::format;
use seer_core::job::{ItemStatus, Outcome, Progress, Stage};
use seer_core::remux::{self, Edits};
use seer_core::transfer::{self, Mode};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
    /// Stream names put right in place, this many across the files.
    FixNames {
        names: usize,
    },
    /// Streams left out of the files, this many.
    RemoveStreams {
        streams: usize,
    },
}

impl Kind {
    fn transfer(mode: Mode) -> Kind {
        match mode {
            Mode::Copy => Kind::Copy,
            Mode::Move => Kind::Move,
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
            Kind::FixNames { .. } | Kind::RemoveStreams { .. } => "Stop Rewrite",
        }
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
            Kind::FixNames { names } => format!("Fixing {}", format::count(names, "name")),
            Kind::RemoveStreams { streams } => {
                format!("Removing {}", format::count(streams, "stream"))
            }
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
            Kind::RemoveStreams { .. } => action,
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
        Kind::FixNames { names } => format!("Fixed {} in {files}", format::count(names, "name")),
        Kind::RemoveStreams { streams } => {
            format!("Removed {} from {files}", format::count(streams, "stream"))
        }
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
    _task: Task<()>,
}

impl Job {
    /// What the folder a transfer goes into says while it runs: "Copying 4
    /// items here…".
    pub fn arriving(&self) -> String {
        format!("{} here…", self.action)
    }
}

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
}

impl Finished {
    /// Whether the status bar still shows it. Success says so briefly; a
    /// stop or a failure stays until it is dismissed, so someone who looked
    /// away during a long job still finds out.
    fn current(&self) -> bool {
        match self.ending {
            _ if self.dismissed => false,
            Ending::Done => self.at.elapsed() < motion::NOTICE,
            Ending::Stopped | Ending::Failed => true,
        }
    }

    /// Whether it waits for Dismiss rather than going by itself.
    pub fn needs_dismissing(&self) -> bool {
        self.ending != Ending::Done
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
        });
        cx.set_global(GlobalJobs(jobs));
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
            .filter(|f| f.unresolved() && Some(f.id) != shown)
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
        }
        // With nothing left to show, the trigger and its popover go, and
        // the popover can no longer say it closed.
        if self.running.is_empty() && self.finished().next().is_none() {
            self.details_open = false;
        }
        self.prune();
        cx.notify();
    }

    /// Stops a job. A transfer ends within a moment, once the device lets
    /// go; a rewrite puts the file in hand back as it was.
    pub fn cancel(&mut self, id: usize, cx: &mut Context<Self>) {
        if let Some(job) = self.running.iter().find(|job| job.id == id) {
            job.progress.cancel();
            cx.notify();
        }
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
        self.start(
            kind,
            count,
            place,
            Some(dest),
            Vec::new(),
            cx,
            move |progress| transfer::run(&sources, &target, mode, progress),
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
        let (id, progress) = self.start(kind, paths.len(), first, None, paths.clone(), cx, {
            move |progress| remux::rewrite_all(&files, progress)
        });
        Some(Started {
            id,
            progress,
            files: paths,
        })
    }

    /// Runs `work` on a background thread as a job of `kind` with `count`
    /// items, and keeps how it ended. `place` is the folder a transfer goes
    /// into, or the first file a rewrite changes.
    #[allow(clippy::too_many_arguments)]
    fn start(
        &mut self,
        kind: Kind,
        count: usize,
        place: String,
        dest: Option<PathBuf>,
        files: Vec<PathBuf>,
        cx: &mut Context<Self>,
        work: impl FnOnce(&Progress) -> Outcome + Send + 'static,
    ) -> (usize, Arc<Progress>) {
        let id = self.next_id;
        self.next_id += 1;
        let progress = Arc::new(Progress::default());
        let label = kind.label(count, &place).into();
        let task = cx.spawn({
            let progress = progress.clone();
            async move |this, cx| {
                let run = progress.clone();
                let outcome = cx.background_spawn(async move { work(&run) }).await;
                this.update(cx, |this, cx| {
                    let job = this.running.iter().position(|job| job.id == id);
                    let files = job
                        .map(|at| this.running.remove(at).files)
                        .unwrap_or_default();
                    this.settle(kind, &files, &outcome, &progress, cx);
                    let (ending, summary) = ending(kind, &outcome, count, &place);
                    this.finish(id, kind, ending, summary, progress, cx);
                    cx.emit(JobsEvent::Finished);
                    cx.notify();
                })
                .ok();
            }
        });
        self.running.push(Job {
            id,
            kind,
            label,
            action: kind.action(count).into(),
            dest,
            files,
            progress: progress.clone(),
            _task: task,
        });
        self.tick(cx);
        cx.notify();
        (id, progress)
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

/// How often running jobs are redrawn.
const TICK: Duration = Duration::from_millis(100);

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
