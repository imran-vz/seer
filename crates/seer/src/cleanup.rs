//! Clean Up: one sheet with two views of the videos under a folder.
//!
//! File Names uses the inspector’s suggestions. It shares the folder walk
//! and job with Streams, but has its own marks and never edits streams.
//!
//! In Streams each row is a film: its name and year, how many streams it has and what
//! they are by kind, and what Clean Up would change. Unfolding a film lists
//! its streams, each of which can be renamed or left out. The options
//! above the table are rules that mark streams in every film at once
//! (stream names, subtitles in other languages, lower-quality copies); any
//! single mark can then be changed by hand. A film whose header carries a
//! title also offers to rename the file after it, unticked: that is only
//! ever done film by film. Each film with something
//! marked has a tick of its own: only ticked films are cleaned up, so a few
//! can be done and the rest left for later.
//!
//! Clean Up starts one job (`jobs`) that rewrites each changed file once,
//! names and streams together, and the table then shows it: each file's
//! progress and how it ended. Run in Background (or Escape) closes the
//! sheet and leaves the job running, followed in the status bar's activity
//! like a copy. A file another job is rewriting is shown as such and left
//! alone; a file that has been rewritten is read again, so what the table
//! says of it is true of the new file.

mod names;

use crate::browser::folder_name;
use crate::jobs::{Jobs, Kind as JobKind};
use crate::library::{Library, Probe, probe_one};
use crate::platform::{self, Command};
use crate::theme::{self, Theme, size, text};
use crate::ui::{self, Tip as _};
use gpui_kit::assets::IconName;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::prelude::*;
use gpui_kit::*;
use names::NameReview;
pub use names::Tab;
use seer_core::cleanup::{self, Copies, Counts, Names, Options, Plan, Rename, Subtitles};
use seer_core::format;
use seer_core::fs::{Entry, Kind, natural_cmp};
use seer_core::job::{Progress, Stage};
use seer_core::probe::{MediaInfo, Stream, StreamKind};
use seer_core::remux::Edits;
use seer_core::titles::{self, Target, Unread};
use std::cmp::Ordering as Order;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub enum CleanupEvent {
    /// The person is finished with the sheet.
    Done,
    /// The rules were changed; they are remembered for next time.
    Options(Options),
}

/// Whether Clean Up can find anything under a folder holding `items`: a
/// video, or a visible folder that may hold one, since it looks at every
/// depth. The one rule behind the toolbar button, the command, the folder's
/// context menu and the Main Menu; re-evaluate it on every listing. Reads
/// nothing from disk.
pub fn worth_reviewing<'a>(items: impl IntoIterator<Item = &'a Entry>) -> bool {
    items
        .into_iter()
        .any(|item| !item.hidden && (item.is_dir() || item.kind == Kind::Video))
}

#[derive(PartialEq)]
enum FileState {
    /// As it was read; its marks can be changed and it can be cleaned up.
    Waiting,
    /// In this sheet's job, behind the file in hand.
    Queued,
    /// In hand, this far through, in whole percent.
    Rewriting(u8),
    /// Rewritten, by this sheet's job or another; being read again.
    Reading,
    Failed(SharedString),
    /// The scan could not read the file, so nothing is known of its streams.
    Unreadable,
    /// Another job has the file in hand. Left alone until it is done.
    Elsewhere,
}

/// One video under the folder.
struct Video {
    path: PathBuf,
    /// Where it is below the folder being cleaned up: "2014/Anjaan (2014)/
    /// Anjaan (2014).mkv".
    place: SharedString,
    /// The film's name, as its file name gives it.
    title: SharedString,
    year: Option<u16>,
    /// `None` when the file could not be read.
    info: Option<Arc<MediaInfo>>,
    counts: Counts,
    /// Its video, audio and subtitle streams in a few words each.
    summary: [SharedString; 3],
    /// What the options in force propose for it.
    plan: Plan,
    /// The name the title in its header would give the file, when that is
    /// not its name already. Offered, never marked by a rule.
    file_name: Option<SharedString>,
    state: FileState,
    /// Rewritten by this sheet.
    cleaned: bool,
    /// Its streams are listed under it.
    expanded: bool,
    /// Ticked: Clean Up takes it on when something in it is marked.
    chosen: bool,
    /// File Names has its own tick and receipt, independent of Streams.
    rename_chosen: bool,
    renamed: bool,
    suggestion: Option<cleanup::Suggestion>,
}

impl Video {
    fn new(path: PathBuf, root: &Path) -> Video {
        let mut video = Video {
            path: PathBuf::new(),
            place: SharedString::default(),
            title: SharedString::default(),
            year: None,
            info: None,
            counts: Counts::default(),
            summary: Default::default(),
            plan: Plan::default(),
            file_name: None,
            state: FileState::Waiting,
            cleaned: false,
            expanded: false,
            chosen: true,
            rename_chosen: true,
            renamed: false,
            suggestion: None,
        };
        video.moved(path, root);
        video
    }

    /// Takes in where the file is: when found, and again once renamed. Its
    /// name and year are read from the path.
    fn moved(&mut self, path: PathBuf, root: &Path) {
        let film = cleanup::film(&path);
        self.place = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string()
            .into();
        self.title = film.title.into();
        self.year = film.year;
        self.path = path;
    }

    /// Takes in what a probe found: now, or again after a rewrite.
    fn read(&mut self, probe: Probe, options: &Options) {
        match probe {
            Probe::Ready(info) => {
                self.counts = Counts::of(&info);
                self.summary = [StreamKind::Video, StreamKind::Audio, StreamKind::Subtitle]
                    .map(|kind| cleanup::describe(&info, kind).join(" · ").into());
                self.plan = cleanup::plan(&info, options);
                self.file_name = cleanup::name_from_title(&info, &self.path).map(Into::into);
                self.info = Some(info);
                self.state = FileState::Waiting;
            }
            _ => {
                self.info = None;
                self.counts = Counts::default();
                self.summary = Default::default();
                self.plan = Plan::default();
                self.file_name = None;
                self.state = FileState::Unreadable;
                self.expanded = false;
            }
        }
    }

    /// Whether its marks can still be changed and it can be cleaned up.
    fn open(&self) -> bool {
        matches!(self.state, FileState::Waiting | FileState::Failed(_))
    }
}

/// What Clean Up would do to one file, as marked.
struct Changes {
    edits: Edits,
    names: usize,
    streams: usize,
    /// The file itself is renamed.
    renamed: bool,
    /// At least one stream stays. A file cannot lose them all.
    keeps: bool,
}

impl Changes {
    fn any(&self) -> bool {
        self.names + self.streams > 0 || self.renamed
    }

    /// How many things it changes, for sorting.
    fn count(&self) -> usize {
        self.names + self.streams + usize::from(self.renamed)
    }
}

/// What Clean Up would do across the folder.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Totals {
    files: usize,
    names: usize,
    streams: usize,
    /// Files to rename.
    renamed: usize,
    /// Files whose contents change, so they are copied and their originals
    /// go to the Trash. A file that is only renamed is not.
    rewritten: usize,
    /// Files marked to lose every stream; they are left out.
    emptied: usize,
    /// Files with something marked that are not ticked; left as they are.
    unticked: usize,
}

/// The job this sheet started, and the file each of its items is.
struct Run {
    id: usize,
    kind: JobKind,
    progress: Arc<Progress>,
    items: Vec<usize>,
    /// Where the files it renames go, by file.
    renames: HashMap<usize, PathBuf>,
    /// Items whose end has been taken in.
    settled: HashSet<usize>,
    /// Still running, as of the last word from `Jobs`.
    running: bool,
}

/// How many streams a film has before its unfolded list starts with the
/// marks that take in all of them.
const MARKS_FROM: usize = 3;

#[derive(Clone, Copy)]
enum Row {
    File(usize),
    /// The marks that take in a whole film: every stream, every subtitle,
    /// none. Above the streams of a film with enough of them to want it.
    Marks(usize),
    /// The name the file's title would give it, on offer.
    FileName(usize),
    /// The file's own title, when it is flagged.
    Title(usize),
    /// A stream, by its place in the file's list.
    Stream(usize, usize),
    /// A folder or item the scan could not look into.
    Unread(usize),
}

/// What the table can be sorted by: each of its columns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sort {
    Name,
    Year,
    Streams,
    Video,
    Audio,
    Subtitles,
    Changes,
}

impl Sort {
    /// The order a first click gives: names and years from the start,
    /// counts from the most.
    fn ascending_first(self) -> bool {
        matches!(self, Sort::Name | Sort::Year)
    }
}

/// What a film is sorted by.
struct SortFacts<'a> {
    title: &'a str,
    place: &'a str,
    year: Option<u16>,
    /// `None` for a file that could not be read.
    counts: Option<Counts>,
    changes: usize,
}

/// The order of two films under `sort`. Unreadable files come last and
/// films with no year after those with one, whichever way the sort runs;
/// ties go by name, then by where the file is.
fn compare(a: &SortFacts, b: &SortFacts, sort: Sort, ascending: bool) -> Order {
    let by_name = || natural_cmp(a.title, b.title).then_with(|| natural_cmp(a.place, b.place));
    let directed = |order: Order| if ascending { order } else { order.reverse() };
    let (Some(ca), Some(cb)) = (a.counts, b.counts) else {
        return b
            .counts
            .is_some()
            .cmp(&a.counts.is_some())
            .then_with(by_name);
    };
    let key = match sort {
        Sort::Name => return directed(by_name()),
        Sort::Year => match (a.year, b.year) {
            (Some(ya), Some(yb)) => directed(ya.cmp(&yb)),
            (ya, yb) => yb.is_some().cmp(&ya.is_some()),
        },
        Sort::Streams => directed(ca.total().cmp(&cb.total())),
        Sort::Video => directed(ca.video.cmp(&cb.video)),
        Sort::Audio => directed(ca.audio.cmp(&cb.audio)),
        Sort::Subtitles => directed(ca.subtitle.cmp(&cb.subtitle)),
        Sort::Changes => directed(a.changes.cmp(&b.changes)),
    };
    key.then_with(by_name)
}

/// Which films the table lists.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Show {
    All,
    /// Only those Clean Up would change, is changing or has changed.
    Changes,
}

#[derive(Clone, Copy, PartialEq)]
enum Column {
    Name,
    Year,
    Streams,
    Video,
    Audio,
    Subtitles,
    Changes,
}

const COLUMNS: [Column; 7] = [
    Column::Name,
    Column::Year,
    Column::Streams,
    Column::Video,
    Column::Audio,
    Column::Subtitles,
    Column::Changes,
];

impl Column {
    fn title(self) -> &'static str {
        match self {
            Column::Name => "Name",
            Column::Year => "Year",
            Column::Streams => "Streams",
            Column::Video => "Video",
            Column::Audio => "Audio",
            Column::Subtitles => "Subtitles",
            Column::Changes => "Changes",
        }
    }

    fn sort(self) -> Sort {
        match self {
            Column::Name => Sort::Name,
            Column::Year => Sort::Year,
            Column::Streams => Sort::Streams,
            Column::Video => Sort::Video,
            Column::Audio => Sort::Audio,
            Column::Subtitles => Sort::Subtitles,
            Column::Changes => Sort::Changes,
        }
    }

    /// Right-aligned, as a column of numbers is.
    fn numeric(self) -> bool {
        matches!(self, Column::Year | Column::Streams)
    }

    /// The gap before it: wider before a left-aligned column that follows
    /// a numeric one.
    fn gap(self) -> Pixels {
        match self {
            Column::Name => px(0.),
            Column::Video => size::COLUMN_GAP_WIDE,
            _ => size::COLUMN_GAP,
        }
    }
}

/// The width of each column in a table `room` wide: Year, Streams and
/// Changes as their tokens say, and what is left shared out in twelve
/// parts to Name (three and a half, never under its floor), Video (two
/// and a half, so "1080p H.264" is whole in a lens beside the sidebar),
/// Audio and Subtitles (three each).
fn column_widths(room: Pixels) -> [Pixels; 7] {
    let gaps = COLUMNS
        .iter()
        .fold(px(0.), |sum, column| sum + column.gap());
    let fixed = size::CLEANUP_YEAR + size::CLEANUP_STREAMS + size::CLEANUP_CHANGES;
    let shared = (room - gaps - fixed).max(px(0.));
    let name = (shared * 3.5 / 12.).max(size::CLEANUP_NAME_MIN).floor();
    let part = (shared - name).max(px(0.)) / 8.5;
    COLUMNS.map(|column| match column {
        Column::Name => name,
        Column::Year => size::CLEANUP_YEAR,
        Column::Streams => size::CLEANUP_STREAMS,
        Column::Video => (part * 2.5).floor(),
        Column::Audio | Column::Subtitles => (part * 3.).floor(),
        Column::Changes => size::CLEANUP_CHANGES,
    })
}

pub struct Cleanup {
    root: PathBuf,
    tab: Tab,
    names: NameReview,
    /// The rules that mark streams in every file.
    options: Options,
    /// Every video found, in the order found. Indexes never change: marks
    /// and a running job refer to them.
    files: Vec<Video>,
    /// Folders (and items) the scan could not look into, so the videos in
    /// them were never read. Listed after the files.
    unread: Vec<Unread>,
    /// The files the table lists, in its order.
    order: Vec<usize>,
    rows: Vec<Row>,
    /// Names the person has marked or unmarked by hand, as (file, name).
    renames: HashMap<(usize, Target), bool>,
    /// Streams the person has marked or unmarked by hand, as (file, stream
    /// index).
    removes: HashMap<(usize, usize), bool>,
    /// Files ticked to be named after their title. None are to begin with.
    file_names: HashSet<usize>,
    /// The film whose tick was last clicked, and the stream whose Remove
    /// mark was, as (file, stream index): where a Shift-click's run starts.
    tick_anchor: Option<usize>,
    mark_anchor: Option<(usize, usize)>,
    sort: (Sort, bool),
    show: Show,
    /// Stashed when switching tabs so each keeps its own filter.
    other_show: Show,
    /// The first `checked` videos have been probed for Streams.
    checked: usize,
    total: Option<usize>,
    /// Some of the videos are in subfolders, so the counts are more than
    /// the folder's own list shows.
    deep: bool,
    scanning: bool,
    /// The latest clean-up, once one has been started.
    run: Option<Run>,
    /// Ends the scan.
    cancel: Arc<AtomicBool>,
    scan: Option<Task<()>>,
    scroll: UniformListScrollHandle,
    /// Keys go to the sheet while it is open.
    focus: FocusHandle,
}

impl EventEmitter<CleanupEvent> for Cleanup {}

impl Focusable for Cleanup {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Cleanup {
    /// The tab showing: the lens bar's Names or Streams.
    pub fn tab(&self) -> Tab {
        self.tab
    }

    /// Shows `tab`, keeping what the walk found. Not while a job this
    /// view started is running.
    pub fn show_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.switch_tab(tab, cx);
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Clean Up opened on `tab`: File Names for Rename Files.
    pub fn on_tab(root: PathBuf, options: Options, tab: Tab, cx: &mut Context<Self>) -> Self {
        let mut this = Self::new(root, options, cx);
        this.switch_tab(tab, cx);
        this
    }

    pub fn new(root: PathBuf, options: Options, cx: &mut Context<Self>) -> Self {
        let mut this = Cleanup {
            root,
            tab: Tab::Streams,
            names: NameReview::default(),
            options,
            files: Vec::new(),
            unread: Vec::new(),
            order: Vec::new(),
            rows: Vec::new(),
            renames: HashMap::new(),
            removes: HashMap::new(),
            file_names: HashSet::new(),
            tick_anchor: None,
            mark_anchor: None,
            sort: (Sort::Name, true),
            show: Show::All,
            other_show: Show::Changes,
            checked: 0,
            total: None,
            deep: false,
            scanning: true,
            run: None,
            cancel: Arc::new(AtomicBool::new(false)),
            scan: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
        };
        // Jobs report several times a second while any runs; the sheet is
        // drawn again only when something it shows has changed.
        cx.observe(&Jobs::global(cx), |this, _, cx| {
            if this.sync(cx) {
                cx.notify();
            }
        })
        .detach();
        this.start_scan(cx);
        this
    }

    /// Whether this sheet's clean-up is running.
    fn applying(&self) -> bool {
        self.run.as_ref().is_some_and(|run| run.running)
    }

    /// Whether stream `index` of file `f` is marked to be left out: by
    /// hand, or else by the rules.
    fn removing(&self, f: usize, index: usize) -> bool {
        self.removes
            .get(&(f, index))
            .copied()
            .unwrap_or_else(|| self.files[f].plan.removal(index).is_some())
    }

    /// Whether `rename` of file `f` is marked to be written: by hand, or
    /// else because the name is flagged. Never on a stream that is going.
    fn renaming(&self, f: usize, rename: &Rename) -> bool {
        let marked = self
            .renames
            .get(&(f, rename.target))
            .copied()
            .unwrap_or(rename.flagged.is_some());
        let going = matches!(rename.target, Target::Stream(index) if self.removing(f, index));
        marked && !going
    }

    /// What file `f`'s row offers for `rename`, and whether it is marked.
    fn offer(&self, f: usize, rename: &Rename) -> Offer {
        Offer {
            current: rename.current.clone(),
            new: rename.new.clone(),
            flagged: rename.flagged.map(|reason| reason.label()),
            marked: self.renaming(f, rename),
            mark: Mark::Name(rename.target),
        }
    }

    /// What Streams would do to file `f`. Nothing for a file that could not be read.
    fn stream_changes(&self, f: usize) -> Changes {
        let file = &self.files[f];
        let Some(info) = &file.info else {
            return Changes {
                edits: Edits::default(),
                names: 0,
                streams: 0,
                renamed: false,
                keeps: true,
            };
        };
        let remove: Vec<usize> = info
            .streams
            .iter()
            .map(|stream| stream.index)
            .filter(|index| self.removing(f, *index))
            .collect();
        let streams = remove.len();
        let renames = file
            .plan
            .renames
            .iter()
            .filter(|rename| self.renaming(f, rename));
        let mut edits = cleanup::edits(renames, remove);
        edits.file_name = file
            .file_name
            .as_ref()
            .filter(|_| self.file_names.contains(&f))
            .map(ToString::to_string);
        Changes {
            names: cleanup::names_written(&edits),
            streams,
            renamed: edits.file_name.is_some(),
            keeps: streams < info.streams.len(),
            edits,
        }
    }

    fn available(&self, f: usize) -> bool {
        self.files[f].open()
            || (self.tab == Tab::FileNames && self.files[f].state == FileState::Unreadable)
    }

    fn chosen(&self, f: usize) -> bool {
        match self.tab {
            Tab::Streams => self.files[f].chosen,
            Tab::FileNames => self.files[f].rename_chosen,
        }
    }

    fn set_chosen(&mut self, f: usize, on: bool) {
        match self.tab {
            Tab::Streams => self.files[f].chosen = on,
            Tab::FileNames => self.files[f].rename_chosen = on,
        }
    }

    /// Whether file `f` can be ticked: it can be changed and what is marked
    /// in it can be done.
    fn choosable(&self, f: usize) -> bool {
        if !self.available(f) {
            return false;
        }
        if self.tab == Tab::FileNames {
            return self.files[f]
                .suggestion
                .as_ref()
                .is_some_and(|s| s.conflict.is_none());
        }
        let changes = self.stream_changes(f);
        changes.any() && changes.keeps
    }

    /// Whether every listed film that can be ticked is.
    fn all_chosen(&self) -> bool {
        let mut choosable = self.order.iter().filter(|f| self.choosable(**f)).peekable();
        choosable.peek().is_some() && choosable.all(|f| self.chosen(*f))
    }

    /// Ticks every listed film, or unticks them all when they already are.
    fn choose_all(&mut self, cx: &mut Context<Self>) {
        if self.applying() {
            return;
        }
        let chosen = !self.all_chosen();
        for at in 0..self.order.len() {
            self.set_chosen(self.order[at], chosen);
        }
        cx.notify();
    }

    /// Ticks or unticks film `f`. With Shift held (`run`), every film
    /// listed from the one last clicked to this one is set the same way.
    fn choose(&mut self, f: usize, on: bool, run: bool, cx: &mut Context<Self>) {
        let place = |file: usize| self.order.iter().position(|listed| *listed == file);
        let ends = self
            .tick_anchor
            .filter(|_| run)
            .and_then(place)
            .zip(place(f));
        match ends {
            Some((a, b)) => {
                for at in a.min(b)..=a.max(b) {
                    self.set_chosen(self.order[at], on);
                }
            }
            None => self.set_chosen(f, on),
        }
        self.tick_anchor = Some(f);
        cx.notify();
    }

    /// Marks or unmarks stream `index` of file `f` to be removed. With
    /// Shift held (`run`), every stream of the film from the one last
    /// clicked to this one is set the same way.
    fn mark_stream(&mut self, f: usize, index: usize, on: bool, run: bool, cx: &mut Context<Self>) {
        let streams: Vec<usize> = self.files[f]
            .info
            .iter()
            .flat_map(|info| info.streams.iter().map(|stream| stream.index))
            .collect();
        let place = |index: usize| streams.iter().position(|stream| *stream == index);
        let ends = self
            .mark_anchor
            .filter(|(file, _)| run && *file == f)
            .and_then(|(_, from)| place(from))
            .zip(place(index));
        match ends {
            Some((a, b)) => {
                for stream in &streams[a.min(b)..=a.max(b)] {
                    self.removes.insert((f, *stream), on);
                }
            }
            None => drop(self.removes.insert((f, index), on)),
        }
        self.mark_anchor = Some((f, index));
        self.marked(f, cx);
    }

    /// A name or a stream of file `f` was marked or unmarked by hand. A
    /// film someone has marked by hand is one they mean to clean up: it is
    /// ticked.
    fn marked(&mut self, f: usize, cx: &mut Context<Self>) {
        self.files[f].chosen = true;
        cx.notify();
    }

    /// Marks every stream of file `f` that `which` picks to be removed, or
    /// with `remove` false unmarks them, whatever the rules say of them.
    fn mark_streams(
        &mut self,
        f: usize,
        which: impl Fn(&Stream) -> bool,
        remove: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(info) = self.files[f].info.clone() else {
            return;
        };
        for stream in info.streams.iter().filter(|stream| which(stream)) {
            self.removes.insert((f, stream.index), remove);
        }
        self.marked(f, cx);
    }

    /// What Clean Up would do now: the ticked files that can be changed
    /// and have something marked.
    fn totals(&self) -> Totals {
        let mut totals = Totals::default();
        if self.tab == Tab::FileNames {
            totals.files = self
                .order
                .iter()
                .filter(|&&f| self.chosen(f) && self.choosable(f))
                .count();
            totals.renamed = totals.files;
            return totals;
        }
        for f in (0..self.checked).filter(|f| self.files[*f].open()) {
            let changes = self.stream_changes(f);
            match (changes.any(), changes.keeps) {
                (false, _) => {}
                (true, false) => totals.emptied += 1,
                (true, true) if !self.chosen(f) => totals.unticked += 1,
                (true, true) => {
                    totals.files += 1;
                    totals.names += changes.names;
                    totals.streams += changes.streams;
                    totals.renamed += usize::from(changes.renamed);
                    totals.rewritten += usize::from(changes.edits.rewrites());
                }
            }
        }
        totals
    }

    /// Brings each file's state up to date with the jobs: this sheet's
    /// own, and any other that has taken one of its files on. A file that
    /// has been rewritten is read again. Says whether anything changed.
    fn sync(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        let mut rewritten = Vec::new();
        let mut moved = Vec::new();
        {
            let jobs = Jobs::global(cx);
            let jobs = jobs.read(cx);
            if let Some(run) = &mut self.run {
                let running = jobs.is_running(run.id);
                changed |= run.running != running;
                run.running = running;
                let items = run.progress.items(0, run.items.len());
                for (at, (f, item)) in run.items.iter().zip(items).enumerate() {
                    if run.settled.contains(&at) {
                        continue;
                    }
                    let file = &mut self.files[*f];
                    let (state, settled) = match item.stage {
                        Stage::Active if running => (
                            FileState::Rewriting(match item.bytes_total {
                                0 => 0,
                                total => (item.bytes_done.min(total) * 100 / total) as u8,
                            }),
                            false,
                        ),
                        Stage::Waiting if running => (FileState::Queued, false),
                        // Stopped before it was done: as it was, and can be
                        // cleaned up again.
                        Stage::Waiting | Stage::Active | Stage::Skipped => {
                            (FileState::Waiting, true)
                        }
                        Stage::Done => {
                            if let Some(to) = run.renames.get(f) {
                                moved.push((file.path.clone(), to.clone()));
                                file.moved(to.clone(), &self.root);
                            }
                            if run.kind == JobKind::Rename {
                                // Nothing inside the file changed. Keep stream marks
                                // and update only the header-based name offer.
                                file.suggestion = None;
                                file.renamed = true;
                                self.file_names.remove(f);
                                file.file_name = file
                                    .info
                                    .as_ref()
                                    .and_then(|info| cleanup::name_from_title(info, &file.path))
                                    .map(Into::into);
                                (FileState::Waiting, true)
                            } else {
                                file.cleaned = true;
                                file.renamed = false;
                                rewritten.push(*f);
                                (FileState::Reading, true)
                            }
                        }
                        Stage::Failed(reason) => (FileState::Failed(reason.into()), true),
                    };
                    if settled {
                        run.settled.insert(at);
                    }
                    if file.state != state {
                        file.state = state;
                        changed = true;
                    }
                }
            }
            let ours: HashSet<usize> = self
                .run
                .iter()
                .filter(|run| run.running)
                .flat_map(|run| run.items.iter().copied())
                .collect();
            let taken: HashSet<&Path> = jobs
                .running()
                .iter()
                .flat_map(|job| job.files.iter().map(PathBuf::as_path))
                .collect();
            for (f, file) in self.files.iter_mut().enumerate() {
                let elsewhere = !ours.contains(&f) && taken.contains(file.path.as_path());
                if elsewhere && (file.open() || file.state == FileState::Unreadable) {
                    file.state = FileState::Elsewhere;
                    changed = true;
                } else if !elsewhere && file.state == FileState::Elsewhere {
                    // That job has let go of it: what was read may no
                    // longer hold.
                    file.state = FileState::Reading;
                    rewritten.push(f);
                    changed = true;
                }
            }
        }
        if !moved.is_empty() {
            // A re-encode waiting on a renamed file follows it.
            Jobs::global(cx).update(cx, |jobs, cx| {
                for (from, to) in &moved {
                    jobs.renamed(from, to, cx);
                }
            });
            self.resort();
        }
        for f in rewritten {
            self.read_again(f, cx);
        }
        changed
    }

    /// Reads file `f` afresh after a rewrite: its streams are not the ones
    /// the table knew, so its marks go and the rules mark it anew.
    fn read_again(&mut self, f: usize, cx: &mut Context<Self>) {
        let path = self.files[f].path.clone();
        let cache = Library::global(cx).read(cx).cache();
        cx.spawn(async move |this, cx| {
            let probe = cx
                .background_spawn(async move { probe_one(&path, cache.as_deref()) })
                .await;
            this.update(cx, |this, cx| {
                this.renames.retain(|(file, _), _| *file != f);
                this.removes.retain(|(file, _), _| *file != f);
                this.file_names.remove(&f);
                let options = this.options;
                this.files[f].read(probe, &options);
                this.rebuild_rows();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        let (root, cancel) = (self.root.clone(), self.cancel.clone());
        cx.spawn(async move |this, cx| {
            let (files, unread) = cx
                .background_spawn(async move {
                    let found = titles::video_files(&root, &cancel);
                    let files = found
                        .files
                        .into_iter()
                        .map(|path| Video::new(path, &root))
                        .collect::<Vec<_>>();
                    (files, found.unread)
                })
                .await;
            this.update(cx, |this, cx| {
                this.total = Some(files.len());
                this.deep = files
                    .iter()
                    .any(|file| file.path.parent() != Some(&this.root))
                    || unread.iter().any(|place| place.path != this.root);
                this.unread = unread;
                this.files = files;
                this.sync(cx);
                // Opened on File Names (Rename Files), the walk feeds that
                // tab; Streams reads the files when it is switched to.
                match this.tab {
                    Tab::Streams => this.scan_streams(cx),
                    Tab::FileNames => this.check_names(cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Only Streams needs probes. Switching tabs drops the pending task.
    /// Resume at the first unfinished batch, using the files' current paths.
    fn scan_streams(&mut self, cx: &mut Context<Self>) {
        self.scanning = self.checked < self.files.len();
        self.resort();
        cx.notify();
        if !self.scanning {
            return;
        }
        let cache = Library::global(cx).read(cx).cache();
        let paths = self.files[self.checked..]
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        self.scan = Some(cx.spawn(async move |this, cx| {
            for batch in paths.chunks(8) {
                let (batch, cache) = (batch.to_vec(), cache.clone());
                let read = cx
                    .background_spawn(async move {
                        batch
                            .into_iter()
                            .map(|path| probe_one(&path, cache.as_deref()))
                            .collect::<Vec<_>>()
                    })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    for probe in read {
                        let file = &mut this.files[this.checked];
                        file.read(probe, &this.options);
                        this.checked += 1;
                    }
                    this.scanning = this.checked < this.files.len();
                    this.resort();
                    this.sync(cx);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        }));
    }

    /// Whether the table lists file `f` under the filter in force.
    fn listed(&self, f: usize) -> bool {
        let file = &self.files[f];
        match self.show {
            Show::All => true,
            Show::Changes => {
                file.cleaned
                    || !matches!(file.state, FileState::Waiting | FileState::Unreadable)
                    || self.stream_changes(f).any()
            }
        }
    }

    /// Works out which files the table lists and in what order, then its
    /// rows. Called when files arrive and when the sort, the filter or the
    /// rules change; never for a single mark, so a row does not move or
    /// vanish under the pointer.
    fn resort(&mut self) {
        if self.tab == Tab::FileNames {
            self.sort_names();
            return;
        }
        let (sort, ascending) = self.sort;
        let mut order: Vec<usize> = (0..self.checked).filter(|f| self.listed(*f)).collect();
        let facts: HashMap<usize, SortFacts> = order
            .iter()
            .map(|&f| {
                let file = &self.files[f];
                let changes = match sort {
                    Sort::Changes => self.stream_changes(f).count(),
                    _ => 0,
                };
                let facts = SortFacts {
                    title: &file.title,
                    place: &file.place,
                    year: file.year,
                    counts: file.info.as_ref().map(|_| file.counts),
                    changes,
                };
                (f, facts)
            })
            .collect();
        order.sort_by(|a, b| compare(&facts[a], &facts[b], sort, ascending));
        drop(facts);
        self.order = order;
        self.rebuild_rows();
    }

    /// Every listed file, the streams of those unfolded under them, then
    /// the places the scan could not read.
    fn rebuild_rows(&mut self) {
        let mut rows = Vec::new();
        for &f in &self.order {
            rows.push(Row::File(f));
            if self.tab == Tab::FileNames {
                continue;
            }
            let file = &self.files[f];
            let Some(info) = file.info.as_ref().filter(|_| file.expanded) else {
                continue;
            };
            // What is about the file as a whole, then its streams.
            if file.file_name.is_some() {
                rows.push(Row::FileName(f));
            }
            if file.plan.rename(Target::Container).is_some() {
                rows.push(Row::Title(f));
            }
            if info.streams.len() >= MARKS_FROM {
                rows.push(Row::Marks(f));
            }
            rows.extend((0..info.streams.len()).map(|s| Row::Stream(f, s)));
        }
        if self.tab == Tab::FileNames {
            rows.extend(
                self.unread
                    .iter()
                    .enumerate()
                    .filter(|(_, place)| self.includes_unread(place))
                    .map(|(i, _)| Row::Unread(i)),
            );
        } else if self.show == Show::All {
            rows.extend((0..self.unread.len()).map(Row::Unread));
        }
        self.rows = rows;
    }

    fn set_sort(&mut self, sort: Sort, cx: &mut Context<Self>) {
        self.sort = match self.sort {
            (current, ascending) if current == sort => (sort, !ascending),
            _ => (sort, sort.ascending_first()),
        };
        self.resort();
        cx.notify();
    }

    fn set_show(&mut self, show: Show, cx: &mut Context<Self>) {
        self.show = show;
        self.resort();
        cx.notify();
    }

    /// Changes the rules: every file that can still be changed is marked
    /// anew by them. Marks made by hand stay. Not while a clean-up runs.
    fn set_options(&mut self, options: Options, cx: &mut Context<Self>) {
        if self.applying() || options == self.options {
            return;
        }
        self.options = options;
        for file in &mut self.files {
            if let Some(info) = &file.info {
                file.plan = cleanup::plan(info, &options);
            }
        }
        self.resort();
        cx.emit(CleanupEvent::Options(options));
        cx.notify();
    }

    /// Unfolds or folds a film's streams.
    fn toggle(&mut self, f: usize, cx: &mut Context<Self>) {
        let file = &mut self.files[f];
        if file.info.is_none() {
            return;
        }
        file.expanded = !file.expanded;
        self.rebuild_rows();
        cx.notify();
    }

    /// Whether every film that can be unfolded is.
    fn all_expanded(&self) -> bool {
        let mut readable = self
            .order
            .iter()
            .map(|f| &self.files[*f])
            .filter(|file| file.info.is_some())
            .peekable();
        readable.peek().is_some() && readable.all(|file| file.expanded)
    }

    /// Unfolds every film listed, or folds them all when they already are.
    fn toggle_all(&mut self, cx: &mut Context<Self>) {
        let expand = !self.all_expanded();
        for &f in &self.order {
            let file = &mut self.files[f];
            file.expanded = expand && file.info.is_some();
        }
        self.rebuild_rows();
        cx.notify();
    }

    /// How many videos were found but could not be read.
    fn unreadable(&self) -> usize {
        self.files[..self.checked]
            .iter()
            .filter(|file| file.info.is_none())
            .count()
    }

    /// Starts one job for the active tab. Closing the sheet leaves it running.
    fn apply(&mut self, cx: &mut Context<Self>) {
        // The table is approved whole: not while rows can still arrive.
        if self.applying() || self.scanning {
            return;
        }
        // Only Streams can have marks outside the current view. File Names
        // must never rename a file hidden by the subfolder switch.
        let mut order = self.order.clone();
        if self.tab == Tab::Streams && order.len() < self.files.len() {
            let listed: HashSet<usize> = order.iter().copied().collect();
            order.extend((0..self.files.len()).filter(|f| !listed.contains(f)));
        }
        let mut index: HashMap<PathBuf, usize> = HashMap::new();
        let mut renames: HashMap<usize, PathBuf> = HashMap::new();
        let (mut names, mut streams) = (0, 0);
        let mut files: Vec<(PathBuf, Edits)> = Vec::new();
        for f in order {
            if !self.available(f) || !self.chosen(f) {
                continue;
            }
            let edits = match self.tab {
                Tab::FileNames => {
                    let Some(edits) = self.files[f]
                        .suggestion
                        .as_ref()
                        .and_then(cleanup::Suggestion::edits)
                    else {
                        continue;
                    };
                    edits
                }
                Tab::Streams => {
                    let changes = self.stream_changes(f);
                    if !changes.any() || !changes.keeps {
                        continue;
                    }
                    names += changes.names + usize::from(changes.renamed);
                    streams += changes.streams;
                    changes.edits
                }
            };
            if let Some(name) = &edits.file_name {
                renames.insert(f, self.files[f].path.with_file_name(name));
            }
            index.insert(self.files[f].path.clone(), f);
            files.push((self.files[f].path.clone(), edits));
        }
        if files.is_empty() {
            return;
        }
        let kind = match self.tab {
            Tab::Streams => JobKind::rewrite(names, streams),
            Tab::FileNames => JobKind::Rename,
        };
        let jobs = Jobs::global(cx);
        let started = jobs.update(cx, |jobs, cx| jobs.rewrite(kind, files, cx));
        let Some(started) = started else {
            // Every file was taken by another job meanwhile.
            self.sync(cx);
            cx.notify();
            return;
        };
        self.run = Some(Run {
            id: started.id,
            kind,
            progress: started.progress,
            // The job's items, in its order, as files of this table.
            items: started
                .files
                .iter()
                .filter_map(|path| index.get(path).copied())
                .collect(),
            renames,
            settled: HashSet::new(),
            running: true,
        });
        self.sync(cx);
        cx.notify();
    }

    /// Stops this sheet's clean-up; the file in hand is left as it was.
    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = self.run.as_ref().filter(|run| run.running) {
            let id = run.id;
            Jobs::global(cx).update(cx, |jobs, cx| jobs.cancel(id, cx));
        }
    }

    /// Closes the sheet. A clean-up that is running carries on in the
    /// background, followed in the status bar.
    fn close(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        cx.emit(CleanupEvent::Done);
    }

    /// What Return does in the compact sheet (a scan that found nothing):
    /// close it, as its default button does. Rewriting files is never one
    /// stray keystroke away: it takes the Clean Up button, focused or
    /// clicked.
    fn confirm(&mut self, cx: &mut Context<Self>) {
        if !self.scanning {
            self.close(cx);
        }
    }

    /// Moves the table by `rows` (negative for up), or to an end.
    fn scroll_by(&mut self, rows: isize, cx: &mut Context<Self>) {
        let last = self.rows.len().saturating_sub(1);
        // Every row is one height, so the offset says which is at the top.
        let offset = self.scroll.0.borrow().base_handle.offset().y;
        let top = (-offset / size::ROW).round() as isize;
        let to = (top + rows).clamp(0, last as isize) as usize;
        self.scroll.scroll_to_item_strict(to, ScrollStrategy::Top);
        cx.notify();
    }

    /// How many rows the table shows at once.
    fn page(&self) -> isize {
        let height = self.scroll.0.borrow().base_handle.bounds().size.height;
        ((height / size::ROW).floor() as isize - 1).max(1)
    }

    /// Page Up, Page Down, Home and End move the table from anywhere in the
    /// sheet; the arrows too while no control has the keyboard.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() || self.rows.is_empty() {
            return;
        }
        let on_sheet = self.focus.is_focused(window);
        let rows = match event.keystroke.key.as_str() {
            "pagedown" => self.page(),
            "pageup" => -self.page(),
            "end" => self.rows.len() as isize,
            "home" => -(self.rows.len() as isize),
            "down" if on_sheet => 1,
            "up" if on_sheet => -1,
            _ => return,
        };
        cx.stop_propagation();
        self.scroll_by(rows, cx);
    }

    /// The line under the sheet's title: what was read and what could not
    /// be, videos and folders alike. Says when the count reaches into
    /// subfolders, so it can be squared with the folder's own list.
    fn status(&self) -> String {
        let folder = folder_name(&self.root);
        if self.tab == Tab::FileNames {
            return self.name_status(&folder);
        }
        let deep = if self.deep {
            ", including subfolders"
        } else {
            ""
        };
        let unreadable = self.unreadable();
        let unread = unread_phrase(unreadable, &self.unread);
        let streams: usize = self.files.iter().map(|file| file.counts.total()).sum();
        let line = |parts: Vec<Option<String>>| {
            parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
        };
        match (self.scanning, self.total) {
            (true, None) => format!("Looking for videos in “{folder}” and its subfolders…"),
            (true, Some(total)) => line(vec![
                Some(format!(
                    "Reading {} of {}{deep}…",
                    self.checked,
                    videos(total)
                )),
                unread,
            ]),
            (false, _) if self.checked == 0 => match unread {
                None => format!("There are no videos in “{folder}” or its subfolders."),
                Some(unread) => format!("No videos found in “{folder}”, but {unread}."),
            },
            (false, _) => line(vec![
                Some(format!("{} in “{folder}”{deep}", videos(self.checked))),
                (streams > 0).then(|| format::count(streams, "stream")),
                unread,
            ]),
        }
    }

    /// The rules, above the table: what to do with stream names, with
    /// subtitles and with lower-quality copies, then which films to list.
    /// Each is one tab stop.
    fn render_options(&self, cx: &mut Context<Self>) -> Div {
        let t = Theme::of(cx).clone();
        let options = self.options;
        let this = cx.entity().downgrade();
        let set = move |change: fn(&mut Options, u8)| {
            let this = this.clone();
            move |value: u8, _: &mut Window, cx: &mut App| {
                this.update(cx, |this, cx| {
                    let mut options = this.options;
                    change(&mut options, value);
                    this.set_options(options, cx);
                })
                .ok();
            }
        };
        let group = |label: &'static str, width: Pixels, control: Div| {
            div()
                .flex()
                .flex_col()
                .flex_none()
                .gap(size::GAP_SMALL)
                .child(
                    div()
                        .text_size(text::SMALL)
                        .line_height(text::SMALL_LINE)
                        .text_color(t.secondary_label)
                        .child(label),
                )
                .child(div().w(width).child(control))
        };
        let names = ui::segmented(
            "cleanup-names",
            &[(0u8, "Leave"), (1, "Standard"), (2, "Remove")],
            match options.names {
                Names::Leave => 0,
                Names::Standard => 1,
                Names::Remove => 2,
            },
            set(|options, value| {
                options.names = match value {
                    0 => Names::Leave,
                    1 => Names::Standard,
                    _ => Names::Remove,
                }
            }),
            cx,
        );
        let subtitles = ui::segmented(
            "cleanup-subtitles",
            &[(0u8, "Keep All"), (1, "English Only")],
            match options.subtitles {
                Subtitles::KeepAll => 0,
                Subtitles::English => 1,
            },
            set(|options, value| {
                options.subtitles = match value {
                    0 => Subtitles::KeepAll,
                    _ => Subtitles::English,
                }
            }),
            cx,
        );
        let copies = ui::segmented(
            "cleanup-copies",
            &[(0u8, "Keep All"), (1, "Best Only")],
            match options.copies {
                Copies::Keep => 0,
                Copies::RemoveLower => 1,
            },
            set(|options, value| {
                options.copies = match value {
                    0 => Copies::Keep,
                    _ => Copies::RemoveLower,
                }
            }),
            cx,
        );
        let show = self.show_switch(cx);
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_end()
            .gap_x(size::GAP_GROUP)
            .gap_y(size::GAP)
            .px(size::SHEET_PADDING)
            .pb(size::PANE_PADDING)
            .child(group("Stream names", size::MODE_SWITCH, names))
            .child(group("Subtitles", size::MODE_SWITCH_SMALL, subtitles))
            .child(group("Duplicate tracks", size::MODE_SWITCH_SMALL, copies))
            .child(div().flex_1())
            .child(group("Show", size::MODE_SWITCH_SMALL, show))
    }

    fn show_switch(&self, cx: &mut Context<Self>) -> Div {
        let this = cx.entity().downgrade();
        ui::segmented(
            "cleanup-show",
            &[(Show::All, "All"), (Show::Changes, "Changes")],
            self.show,
            move |show, _, cx| {
                this.update(cx, |this, cx| this.set_show(show, cx)).ok();
            },
            cx,
        )
    }

    /// The table's titles. Each sorts by its column, and again to reverse;
    /// each is a tab stop. Before them, the button that unfolds every film.
    fn render_header(&self, widths: [Pixels; 7], cx: &mut Context<Self>) -> Div {
        let t = Theme::of(cx).clone();
        let (sort, ascending) = self.sort;
        let weak = cx.entity().downgrade();
        let choose = ui::Checkbox::new("choose-all", self.all_chosen())
            .accessible_label("Select all listed videos")
            .disabled(self.applying() || !self.order.iter().any(|f| self.choosable(*f)))
            .on_toggle(move |_, _, cx| {
                weak.update(cx, |this, cx| this.choose_all(cx)).ok();
            });
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .h(size::HEADER_ROW)
            .px(size::SHEET_PADDING)
            .bg(t.surface_raised)
            .border_y(size::HAIRLINE)
            .border_color(t.separator)
            .text_size(text::SMALL)
            .line_height(text::SMALL_LINE)
            .child(
                div()
                    .id("choose-all-slot")
                    .flex()
                    .flex_none()
                    .w(size::CHECKBOX)
                    .mr(size::GAP)
                    .child(choose)
                    .tip("Tick or untick every video listed", None),
            );
        if self.tab == Tab::FileNames {
            return self.name_columns(header, cx);
        }
        let all = self.all_expanded();
        let unfold = ui::IconButton::new(
            "unfold-all",
            if all {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            },
            if all {
                "Hide Every Film’s Streams"
            } else {
                "Show Every Film’s Streams"
            },
        )
        .accessible_label("Every film’s streams")
        .pressed(all)
        .small()
        .on_click(cx.listener(|this, _, _, cx| this.toggle_all(cx)));
        let titles = COLUMNS.iter().zip(widths).map(|(column, width)| {
            let by = column.sort();
            ui::column_title(
                column.title(),
                column.title(),
                column.numeric(),
                (by == sort).then_some(ascending),
                true,
                cx,
            )
            .flex_none()
            .w(width)
            .ml(column.gap())
            .on_click(cx.listener(move |this, _, _, cx| this.set_sort(by, cx)))
        });
        header
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(size::CONTROL_SMALL)
                    .mr(size::GAP)
                    .child(unfold),
            )
            .children(titles)
    }

    /// What the Changes column says of file `f`: where it stands in a job,
    /// how its rewrite ended, or what is marked in it.
    fn render_state(&self, f: usize, cx: &App) -> Stateful<Div> {
        let t = Theme::of(cx);
        let file = &self.files[f];
        let cell = div().id(("state", f)).min_w_0().truncate();
        match &file.state {
            FileState::Queued => cell.text_color(t.secondary_label).child("Waiting"),
            FileState::Rewriting(percent) => cell
                .text_color(t.secondary_label)
                .child(format!("Rewriting… {percent}%")),
            FileState::Reading => cell.text_color(t.secondary_label).child("Reading…"),
            FileState::Elsewhere => cell
                .text_color(t.secondary_label)
                .child("Being rewritten")
                .tip(
                    "Another job is rewriting this file. It’s read again when that is done.",
                    None,
                ),
            FileState::Failed(message) => cell
                .text_color(t.red)
                .child("Not changed")
                .tip(message.clone(), None),
            FileState::Unreadable => cell.text_color(t.orange).child("Couldn’t be read").tip(
                "Seer couldn’t read this file, so its streams aren’t known.",
                None,
            ),
            FileState::Waiting => {
                let changes = self.stream_changes(f);
                match (changes.any(), changes.keeps, file.cleaned) {
                    (true, false, _) => cell
                        .text_color(t.orange)
                        .child("Must keep a stream")
                        .tip(
                            "Every stream is marked. A file keeps at least one, so this one is left as it is.",
                            None,
                        ),
                    (true, true, _) => cell
                        .when(!file.chosen, |this| this.text_color(t.secondary_label))
                        .child(changes_label(changes.names, changes.streams, changes.renamed)),
                    (false, _, true) => cell.text_color(t.green).child("Cleaned up"),
                    (false, _, false) => cell,
                }
            }
        }
    }

    /// A film's row: the chevron that unfolds its streams, its name, year
    /// and stream count, each kind's count and what they are, then what
    /// Clean Up would change. Clicking the row unfolds it too.
    fn render_file(&self, f: usize, widths: [Pixels; 7], cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::of(cx).clone();
        let file = &self.files[f];
        let readable = file.info.is_some();
        let chevron = readable.then(|| {
            ui::IconButton::new(
                ("unfold", f),
                if file.expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                if file.expanded {
                    "Hide Streams"
                } else {
                    "Show Streams"
                },
            )
            .accessible_label(format!("Streams of {}", file.title))
            .pressed(file.expanded)
            .small()
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle(f, cx);
            }))
        });
        // A count, then what it counts in secondary; a dash for a kind the
        // file lacks.
        let media = |id: &'static str, count: usize, what: &SharedString| {
            let cell = div()
                .id((id, f))
                .flex()
                .items_center()
                .gap(size::GAP)
                .min_w_0();
            match (readable, count) {
                (false, _) => cell,
                (true, 0) => cell.text_color(t.tertiary_label).child("—"),
                (true, count) => cell
                    .child(div().flex_none().child(count.to_string()))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(t.secondary_label)
                            .child(what.clone()),
                    )
                    .tip(what.clone(), None),
            }
        };
        let cell = |column: Column, content: AnyElement| {
            let width = widths[COLUMNS.iter().position(|c| *c == column).unwrap_or(0)];
            div()
                .flex()
                .flex_none()
                .w(width)
                .ml(column.gap())
                .min_w_0()
                .when(column.numeric(), |this| this.justify_end())
                .child(content)
        };
        // Its tick, once something in it is marked: only ticked films are
        // cleaned up.
        let weak = cx.entity().downgrade();
        let choose = (self.choosable(f)
            || (file.chosen && !file.open() && self.stream_changes(f).any()))
        .then(|| {
            ui::Checkbox::new(("choose", f), file.chosen)
                .accessible_label(format!("Clean up {}", file.title))
                .disabled(self.applying() || !file.open())
                .on_toggle(move |on, window, cx| {
                    let run = window.modifiers().shift;
                    weak.update(cx, |this, cx| this.choose(f, on, run, cx)).ok();
                })
        });
        let year = file.year.map(|year| year.to_string()).unwrap_or_default();
        let streams = match readable {
            true => file.counts.total().to_string(),
            false => String::new(),
        };
        div()
            .id(("film", f))
            .flex()
            .items_center()
            .w_full()
            .h(size::ROW)
            .px(size::SHEET_PADDING)
            .font_features(theme::tabular())
            .when(readable, |this| {
                this.on_click(cx.listener(move |this, _, _, cx| this.toggle(f, cx)))
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(size::CHECKBOX)
                    .mr(size::GAP)
                    .children(choose),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(size::CONTROL_SMALL)
                    .mr(size::GAP)
                    .children(chevron),
            )
            .child(cell(
                Column::Name,
                div()
                    .id(("name", f))
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .child(file.title.clone())
                    .tip(file.place.clone(), None)
                    .into_any_element(),
            ))
            .child(cell(
                Column::Year,
                div()
                    .text_color(t.secondary_label)
                    .child(year)
                    .into_any_element(),
            ))
            .child(cell(
                Column::Streams,
                div().child(streams).into_any_element(),
            ))
            .child(cell(
                Column::Video,
                media("video", file.counts.video, &file.summary[0]).into_any_element(),
            ))
            .child(cell(
                Column::Audio,
                media("audio", file.counts.audio, &file.summary[1]).into_any_element(),
            ))
            .child(cell(
                Column::Subtitles,
                media("subtitles", file.counts.subtitle, &file.summary[2]).into_any_element(),
            ))
            .child(cell(
                Column::Changes,
                self.render_state(f, cx)
                    .text_size(text::SMALL)
                    .into_any_element(),
            ))
            .into_any_element()
    }

    /// A row under an unfolded film, for one of its streams, for its own
    /// title or for its file name: what it is, its name (struck through,
    /// with the new one, when it is marked to be renamed), why a rule
    /// marked it, then its marks: Rename, where a name can change, and
    /// Remove, for a stream.
    #[allow(clippy::too_many_arguments)]
    fn render_detail(
        &self,
        f: usize,
        key: usize,
        what: (String, String),
        offer: Option<Offer>,
        title: Option<&str>,
        stream: Option<usize>,
        widths: [Pixels; 7],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = Theme::of(cx).clone();
        let file = &self.files[f];
        let locked = self.applying() || !file.open();
        let removing = stream.is_some_and(|index| self.removing(f, index));
        let renaming = offer.as_ref().is_some_and(|offer| offer.marked);
        let spoken = match what.1.is_empty() {
            true => what.0.clone(),
            false => format!("{}, {}", what.0, what.1),
        };
        // Why a rule marked it; nothing for a mark made by hand.
        let reason = match (removing, renaming) {
            (true, _) => stream
                .and_then(|index| file.plan.removal(index))
                .map(|why| why.label()),
            (false, true) => offer.as_ref().and_then(|offer| offer.flagged),
            (false, false) => None,
        };
        let no_name = || SharedString::new_static("No name");
        let old: SharedString = match &offer {
            Some(offer) => offer.current.clone().map_or_else(no_name, Into::into),
            None => title
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map_or_else(no_name, |title| title.to_owned().into()),
        };
        let new: Option<SharedString> = offer
            .as_ref()
            .map(|offer| offer.new.clone().map_or_else(no_name, Into::into));
        // A name that will be replaced is struck through and its new name
        // reads as the result; one that stays reads as it is, with what is
        // on offer after it in secondary.
        let named = offer.as_ref().is_some_and(|offer| offer.current.is_some()) || title.is_some();
        // The whole of it, for a name too long for its row.
        let full: Option<SharedString> = match (&new, named) {
            (Some(new), _) if !removing => Some(format!("{old} → {new}").into()),
            (_, true) => Some(old.clone()),
            _ => None,
        };
        let name = div()
            .id(("names", key))
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap(size::GAP)
            .when_some(full, |this, full| this.tip(full, None))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(match (renaming || removing, named) {
                        (false, true) => t.label,
                        _ => t.secondary_label,
                    })
                    .when(renaming || removing, |this| this.line_through())
                    // A stream that is going has no name to strike out
                    // unless it was given one.
                    .when(named || !removing, |this| this.child(old.clone())),
            )
            .when_some(new.clone().filter(|_| !removing), |this, new| {
                this.child(div().flex_none().text_color(t.secondary_label).child("→"))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(if renaming { t.label } else { t.secondary_label })
                            .child(new),
                    )
            });
        let weak = cx.entity().downgrade();
        let rename_mark = offer.map(|offer| {
            let mark = offer.mark;
            let entity = weak.clone();
            let words = spoken_edit(
                &spoken,
                &old,
                new.as_deref().unwrap_or("No name"),
                offer.flagged,
            );
            ui::Checkbox::new(("rename", key), renaming)
                .accessible_label(words)
                .disabled(locked || removing)
                .label(div().child("Rename"))
                .on_toggle(move |on, _, cx| {
                    entity
                        .update(cx, |this, cx| {
                            match (mark, on) {
                                (Mark::Name(target), _) => {
                                    this.renames.insert((f, target), on);
                                }
                                (Mark::File, true) => {
                                    this.file_names.insert(f);
                                }
                                (Mark::File, false) => {
                                    this.file_names.remove(&f);
                                }
                            }
                            this.marked(f, cx);
                        })
                        .ok();
                })
        });
        let remove_mark = stream.map(|index| {
            let entity = weak.clone();
            ui::Checkbox::new(("remove", key), removing)
                .accessible_label(format!("Remove {spoken}"))
                .when(removing, |this| {
                    this.accessible_description("Will be removed")
                })
                .disabled(locked)
                .label(div().child("Remove"))
                .on_toggle(move |on, window, cx| {
                    let run = window.modifiers().shift;
                    entity
                        .update(cx, |this, cx| this.mark_stream(f, index, on, run, cx))
                        .ok();
                })
        });
        // The stream's own column runs under Name, Year and Streams, so
        // its name starts where the film's media columns do.
        let lead = widths[0] + Column::Year.gap() + widths[1] + Column::Streams.gap() + widths[2];
        div()
            .id(("detail", key))
            .flex()
            .items_center()
            .w_full()
            .h(size::ROW)
            .pl(size::SHEET_PADDING + row_lead())
            .pr(size::SHEET_PADDING)
            .bg(t.fill)
            .font_features(theme::tabular())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(lead)
                    .min_w_0()
                    .gap(size::GAP)
                    .when(removing, |this| this.line_through())
                    .child(
                        div()
                            .flex_none()
                            .text_color(if removing { t.secondary_label } else { t.label })
                            .child(what.0),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(t.secondary_label)
                            .child(what.1),
                    ),
            )
            .child(name.ml(Column::Video.gap()))
            .when_some(reason, |this, reason| {
                this.child(
                    div()
                        .flex_none()
                        .ml(size::COLUMN_GAP)
                        .text_size(text::SMALL)
                        .text_color(t.secondary_label)
                        .child(reason),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(size::CLEANUP_MARK)
                    .ml(size::COLUMN_GAP)
                    .children(rename_mark),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(size::CLEANUP_MARK)
                    .children(remove_mark),
            )
            .into_any_element()
    }

    /// The first row under an unfolded film with many streams: marks all
    /// of them, or all its subtitles, to be removed, or none, so the few to
    /// keep can be unticked instead of the many to remove ticked.
    fn render_marks(&self, f: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::of(cx).clone();
        let file = &self.files[f];
        let locked = self.applying() || !file.open();
        let (mut subtitles, mut marked) = (0, 0);
        for stream in file.info.iter().flat_map(|info| &info.streams) {
            subtitles += usize::from(stream.kind == StreamKind::Subtitle);
            marked += usize::from(self.removing(f, stream.index));
        }
        let button = |id: &'static str, label: &'static str| {
            ui::Button::new((id, f), label).small().disabled(locked)
        };
        div()
            .id(("marks", f))
            .flex()
            .items_center()
            .w_full()
            .h(size::ROW)
            .pl(size::SHEET_PADDING + row_lead())
            .pr(size::SHEET_PADDING)
            .gap(size::GAP)
            .bg(t.fill)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(text::SMALL)
                    .text_color(t.secondary_label)
                    .child("Mark to remove, then untick what to keep"),
            )
            .child(button("mark-all", "Mark All").on_click(
                cx.listener(move |this, _, _, cx| this.mark_streams(f, |_| true, true, cx)),
            ))
            .when(subtitles > 1, |this| {
                this.child(
                    button("mark-subtitles", "Mark Subtitles").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.mark_streams(f, |s| s.kind == StreamKind::Subtitle, true, cx)
                        },
                    )),
                )
            })
            .child(
                button("unmark-all", "Unmark All")
                    .disabled(locked || marked == 0)
                    .on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.mark_streams(f, |_| true, false, cx)
                        }),
                    ),
            )
            .into_any_element()
    }

    /// The rows in `range`, as the list asks for them.
    fn render_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let widths = column_widths(table_room(window, cx));
        range
            .map(|r| match self.rows[r] {
                Row::File(f) if self.tab == Tab::FileNames => self.render_name(f, r, cx),
                Row::File(f) => self.render_file(f, widths, cx),
                Row::Marks(f) => self.render_marks(f, cx),
                Row::FileName(f) => {
                    let file = &self.files[f];
                    let offer = file.file_name.as_ref().map(|name| Offer {
                        current: file
                            .path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned()),
                        new: Some(name.to_string()),
                        flagged: None,
                        marked: self.file_names.contains(&f),
                        mark: Mark::File,
                    });
                    self.render_detail(
                        f,
                        detail_key(f, Detail::FileName),
                        ("File name".to_owned(), "From its title".to_owned()),
                        offer,
                        None,
                        None,
                        widths,
                        cx,
                    )
                }
                Row::Title(f) => {
                    let offer = self.files[f]
                        .plan
                        .rename(Target::Container)
                        .map(|rename| self.offer(f, rename));
                    self.render_detail(
                        f,
                        detail_key(f, Detail::Title),
                        ("File title".to_owned(), String::new()),
                        offer,
                        None,
                        None,
                        widths,
                        cx,
                    )
                }
                Row::Stream(f, s) => {
                    let Some(info) = self.files[f].info.clone() else {
                        return div().h(size::ROW).into_any_element();
                    };
                    let stream = &info.streams[s];
                    let offer = self.files[f]
                        .plan
                        .rename(Target::Stream(stream.index))
                        .map(|rename| self.offer(f, rename));
                    self.render_detail(
                        f,
                        detail_key(f, Detail::Stream(s)),
                        stream_label(&info, stream),
                        offer,
                        stream.title.as_deref(),
                        Some(stream.index),
                        widths,
                        cx,
                    )
                }
                Row::Unread(u) => self.render_unread(u, cx),
            })
            .collect()
    }

    /// A folder or item the scan could not look into.
    fn render_unread(&self, u: usize, cx: &App) -> AnyElement {
        let t = Theme::of(cx);
        let place = &self.unread[u];
        let (glyph, why) = match place.folder {
            true => (
                ui::Glyph::Folder,
                "Seer couldn’t open this folder, so the videos in it weren’t read.",
            ),
            false => (
                ui::Glyph::Other,
                "Seer couldn’t tell what this item is, so it wasn’t read.",
            ),
        };
        let name = match place.path == self.root {
            true => folder_name(&self.root),
            false => place
                .path
                .strip_prefix(&self.root)
                .unwrap_or(&place.path)
                .display()
                .to_string(),
        };
        div()
            .id(("unread", u))
            .flex()
            .items_center()
            .w_full()
            .h(size::ROW)
            .px(size::SHEET_PADDING)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(size::CONTROL_SMALL)
                    .ml(size::CHECKBOX + size::GAP)
                    .mr(size::GAP)
                    .child(ui::kind_glyph(glyph, None, cx)),
            )
            .child(div().flex_1().min_w_0().truncate().child(name))
            .child(
                div()
                    .id(("unread-state", u))
                    .flex_none()
                    .text_size(text::SMALL)
                    .text_color(t.orange)
                    .child("Couldn’t be read")
                    .tip(why, None),
            )
            .into_any_element()
    }
}

/// The room the table's columns share in the sheet: the sheet's width less
/// its margins and the chevron that leads each row.
fn table_room(window: &Window, cx: &App) -> Pixels {
    let sheet = ui::docked_width(window, cx);
    sheet - size::HAIRLINE * 2. - size::SHEET_PADDING * 2. - row_lead()
}

/// What comes before a row's columns: its tick, then its chevron.
fn row_lead() -> Pixels {
    size::CHECKBOX + size::GAP + size::CONTROL_SMALL + size::GAP
}

/// A name on offer in a row under an unfolded film: a stream's, the
/// file's title, or the file's own name.
struct Offer {
    /// The name now, when there is one.
    current: Option<String>,
    /// The name it would get. `None` removes it.
    new: Option<String>,
    /// Why a rule marked it.
    flagged: Option<&'static str>,
    /// Marked to be written, by hand or by a rule.
    marked: bool,
    mark: Mark,
}

/// What a row's Rename mark sets.
#[derive(Clone, Copy)]
enum Mark {
    /// A name inside the file.
    Name(Target),
    /// The file's own name.
    File,
}

/// Which row under a film.
enum Detail {
    FileName,
    Title,
    /// A stream, by its place in the file's list.
    Stream(usize),
}

/// A number that tells the rows under file `f` apart, for their ids.
fn detail_key(f: usize, detail: Detail) -> usize {
    (f << 12)
        | match detail {
            Detail::FileName => 0,
            Detail::Title => 1,
            Detail::Stream(s) => s + 2,
        }
}

/// What the Changes column says of a file with marks: "Rename 2", "Remove
/// 3", "File name · Rename 2 · Remove 3".
fn changes_label(names: usize, streams: usize, renamed: bool) -> String {
    let file = renamed.then(|| "File name".to_owned());
    let parts: Vec<String> = file
        .into_iter()
        .chain(
            [(names, "Rename"), (streams, "Remove")]
                .into_iter()
                .filter(|(n, _)| *n > 0)
                .map(|(n, verb)| format!("{verb} {n}")),
        )
        .collect();
    parts.join(" · ")
}

/// What Clean Up will do, for the footer: "12 names to fix, 240 streams to
/// remove and 3 files to rename in 96 videos."
fn plan_note(totals: Totals) -> String {
    let parts: Vec<String> = [
        (totals.names, "name", "fix"),
        (totals.streams, "stream", "remove"),
        (totals.renamed, "file", "rename"),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, noun, verb)| format!("{} to {verb}", format::count(n, noun)))
    .collect();
    let listed = match parts.as_slice() {
        [rest @ .., last] if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => parts.join(""),
    };
    let rest = match totals.unticked {
        0 => String::new(),
        n => format!(" {n} more not ticked."),
    };
    format!("{listed} in {}.{rest}", videos(totals.files))
}

/// A stream in words a person can match to the file: its kind, numbered
/// among streams of that kind when there is more than one, then what it is
/// and how it is flagged. ("Audio 2", "Stereo AAC Tamil · Default"),
/// ("Subtitle 3", "French · SRT"), ("Video", "1080p H.264").
fn stream_label(info: &MediaInfo, stream: &Stream) -> (String, String) {
    let siblings: Vec<usize> = info.streams_of(stream.kind).map(|s| s.index).collect();
    let kind = match siblings.iter().position(|&s| s == stream.index) {
        Some(n) if siblings.len() > 1 => format!("{} {}", stream.kind.label(), n + 1),
        _ => stream.kind.label().to_owned(),
    };
    let mut parts = vec![cleanup::stream_summary(stream)];
    // A subtitle that says its language is named by it; its format follows.
    if stream.kind == StreamKind::Subtitle && stream.language.is_some() {
        parts.push(format::codec(&stream.codec));
    }
    let flags = [
        (stream.flags.default && siblings.len() > 1, "Default"),
        (stream.flags.commentary, "Commentary"),
        (stream.flags.original, "Original"),
        (stream.flags.dub, "Dub"),
    ];
    parts.extend(
        flags
            .into_iter()
            .filter(|(on, _)| *on)
            .map(|(_, flag)| flag.to_owned()),
    );
    (kind, parts.join(" · "))
}

/// A rename as words, for assistive technology: "Audio 2, Stereo AAC Tamil:
/// “www.site.io” to “Stereo AAC”. Contains a web address." The mark's own
/// state is announced with it.
fn spoken_edit(stream: &str, old: &str, new: &str, reason: Option<&str>) -> String {
    let reason = reason
        .map(|reason| format!(" {reason}."))
        .unwrap_or_default();
    format!("{stream}: “{old}” to “{new}”.{reason}")
}

/// What could not be read, for the status line: "1 couldn’t be read" when
/// it is only videos (it follows "7 videos"), else each kind named, "1
/// video and 1 folder couldn’t be read". `None` when everything was read.
fn unread_phrase(videos_unread: usize, places: &[Unread]) -> Option<String> {
    let folders = places.iter().filter(|place| place.folder).count();
    let items = places.len() - folders;
    if folders == 0 && items == 0 {
        return (videos_unread > 0).then(|| format!("{videos_unread} couldn’t be read"));
    }
    let counted = |n: usize, noun: &str| (n > 0).then(|| format::count(n, noun));
    let parts: Vec<String> = [
        counted(videos_unread, "video"),
        counted(folders, "folder"),
        counted(items, "item"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let named = match parts.as_slice() {
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        [] => return None,
    };
    Some(format!("{named} couldn’t be read"))
}

fn videos(n: usize) -> String {
    format::count(n, "video")
}

impl Render for Cleanup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::of(cx).clone();
        let this = cx.entity().downgrade();
        let (dismiss, confirm) = (this.clone(), this.clone());
        // A control that had the keyboard may have scrolled out of the
        // table: the sheet takes the keyboard back, so its keys still work.
        // Docked, the sidebar and the titlebar may hold it instead.
        if window.focused(cx).is_none() {
            let focus = self.focus.clone();
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        }

        let mut sheet = ui::Sheet::new(
            "clean-up",
            platform::label(Command::CleanUp).trim_end_matches('…'),
        )
        .status(self.status())
        .focus(&self.focus)
        .docked()
        .on_dismiss(move |_, cx| {
            // Escape closes; a running clean-up carries on in the background.
            dismiss.update(cx, |this, cx| this.close(cx)).ok();
        })
        .on_confirm(move |_, cx| {
            confirm.update(cx, |this, cx| this.confirm(cx)).ok();
        });

        let close = |id: &'static str, label: &'static str, cx: &mut Context<Self>| {
            ui::Button::new(id, label).on_click(cx.listener(|this, _, _, cx| this.close(cx)))
        };
        let fraction = match self.total {
            Some(total) if total > 0 => self.checked as f32 / total as f32,
            _ => 0.,
        };

        if self.files.is_empty() && self.unread.is_empty() {
            // Still looking, or nothing found: the compact sheet, with no
            // table and no rules.
            return match self.scanning {
                true => sheet.note(ui::progress_bar(fraction, cx)).button(close(
                    "cancel-cleanup",
                    "Cancel",
                    cx,
                )),
                false => sheet.button(close("close-cleanup", "Done", cx).primary()),
            }
            .into_any_element();
        }

        let widths = column_widths(table_room(window, cx));
        let table = match self.rows.is_empty() {
            true => div()
                .flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(t.secondary_label)
                .child(match self.scanning {
                    true if self.tab == Tab::FileNames => "Checking file names…",
                    false if self.tab == Tab::FileNames => self.empty_names(),
                    true => "No changes found yet.",
                    false => "Nothing to change with these rules. Show All lists every video.",
                })
                .into_any_element(),
            false => uniform_list(
                "cleanup-rows",
                self.rows.len(),
                cx.processor(|this, range, window, cx| this.render_rows(range, window, cx)),
            )
            .track_scroll(&self.scroll)
            .size_full()
            .into_any_element(),
        };
        sheet = sheet.fill().body(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .text_size(text::BODY)
                .line_height(text::BODY_LINE)
                .child(match self.tab {
                    Tab::Streams => self.render_options(cx),
                    Tab::FileNames => self.name_options(cx),
                })
                .child(self.render_header(widths, cx))
                .child(
                    div().relative().flex_1().min_h_0().child(table).child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .bottom_0()
                            .w(Scrollbar::width())
                            .child(Scrollbar::vertical(&self.scroll).viewport_from_layout()),
                    ),
                ),
        );

        let totals = self.totals();
        let label = match totals.files {
            0 => "Clean Up".to_owned(),
            n => format!("Clean Up {}", format::count(n, "Video")),
        };
        let sheet = if let Some(run) = self.run.as_ref().filter(|run| run.running) {
            // While it runs: which file it is on, and either way out of the
            // sheet. Running it in the background closes the sheet and
            // leaves the job to the status bar's activity.
            let detail = run.progress.detail();
            let stopping = run.progress.cancelled();
            let total = detail.items;
            let at = detail.active.unwrap_or(detail.files_done as usize) + 1;
            let note = match stopping {
                false if run.kind == JobKind::Rename => {
                    format!("Renaming file {} of {total}…", at.min(total))
                }
                true => "Stopping… The file in hand is left as it was.".to_owned(),
                false => format!(
                    "Rewriting file {} of {total}. It carries on if you close this.",
                    at.min(total)
                ),
            };
            sheet
                .note(div().font_features(theme::tabular()).child(note))
                .button(
                    ui::Button::new("stop-cleanup", run.kind.stop_label())
                        .disabled(stopping)
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
                .button(
                    ui::Button::new("background-cleanup", "Run in Background")
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                )
        } else if self.tab == Tab::FileNames {
            self.name_footer(sheet, totals.files, cx)
        } else if self.scanning {
            // Rows arrive while the scan runs; the table is approved once
            // it is whole, so Clean Up waits for the scan.
            sheet
                .note(ui::progress_bar(fraction, cx))
                .button(close("cancel-cleanup", "Cancel", cx))
                .button(
                    ui::Button::new("apply-cleanup", label)
                        .primary()
                        .disabled(true),
                )
        } else if totals.files == 0 {
            // Nothing marked, or everything done.
            let cleaned = self.files.iter().filter(|file| file.cleaned).count();
            let note = match (totals.unticked, cleaned, totals.emptied) {
                (0, 0, 0) => {
                    "Nothing is marked. Unfold a video to rename or remove its streams.".to_owned()
                }
                (0, 0, _) => "A file keeps at least one stream.".to_owned(),
                (0, n, _) => format!("Cleaned up {}.", videos(n)),
                (n, 0, _) => {
                    format!("No video is ticked. Tick the ones to clean up; {n} have changes.")
                }
                (n, cleaned, _) => format!(
                    "Cleaned up {}. {n} more with changes not ticked.",
                    videos(cleaned)
                ),
            };
            sheet
                .note(note)
                .button(close("close-cleanup", "Done", cx).primary())
        } else {
            let trash = platform::trash();
            // A file that is only renamed is not rewritten.
            let rewrite = match totals.rewritten {
                0 => String::new(),
                1 => format!(" Rewritten without re-encoding. The original goes to the {trash}."),
                _ => format!(" Rewritten without re-encoding. Originals go to the {trash}."),
            };
            // Before anything is applied there is nothing to cancel: Files
            // and Escape leave the lens.
            let done = self
                .files
                .iter()
                .any(|file| file.cleaned)
                .then(|| close("close-cleanup", "Done", cx));
            sheet
                .note(format!("{}{rewrite}", plan_note(totals)))
                .when_some(done, |sheet, done| sheet.button(done))
                .button(
                    ui::Button::new("apply-cleanup", label)
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                )
        };
        // The sheet covers the window; the keys that move its table are
        // heard from anywhere in it.
        div()
            .absolute()
            .inset_0()
            .on_key_down(cx.listener(Self::key_down))
            .child(sheet)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI's own `test` attribute would shadow the standard one.
    use super::{
        Column, Sort, SortFacts, Totals, changes_label, column_widths, compare, plan_note,
        spoken_edit, stream_label, unread_phrase, worth_reviewing,
    };
    use crate::theme::size;
    use gpui_kit::px;
    use seer_core::cleanup::Counts;
    use seer_core::fs::{Entry, Kind};
    use seer_core::probe::{MediaInfo, Stream, StreamKind};
    use seer_core::titles::Unread;
    use std::path::{Path, PathBuf};

    fn entry(name: &str, kind: Kind, hidden: bool) -> Entry {
        Entry {
            name: name.into(),
            path: Path::new("/media").join(name),
            kind,
            size: 0,
            modified: None,
            hidden,
        }
    }

    #[test]
    fn clean_up_is_offered_only_where_videos_can_be() {
        let notes = entry("notes.txt", Kind::from_extension("txt"), false);
        let hidden = entry(".cache", Kind::Folder, true);
        assert!(!worth_reviewing([&notes, &hidden]));
        assert!(!worth_reviewing([]));
        let folder = entry("Clips", Kind::Folder, false);
        assert!(worth_reviewing([&notes, &folder]));
        let video = entry("Trip.MKV", Kind::Video, false);
        assert!(worth_reviewing([&notes, &video]));
    }

    fn stream(index: usize, kind: StreamKind, codec: &str, language: Option<&str>) -> Stream {
        Stream {
            language: language.map(str::to_owned),
            channels: Some(2),
            ..Stream::new(index, kind, codec)
        }
    }

    #[test]
    fn streams_are_told_apart_by_number_and_language() {
        let mut default = stream(1, StreamKind::Audio, "aac", Some("hin"));
        default.flags.default = true;
        let mut forced = stream(4, StreamKind::Subtitle, "subrip", Some("eng"));
        forced.flags.forced = true;
        let info = MediaInfo {
            container: "matroska".into(),
            container_description: "Matroska".into(),
            duration: 60.,
            streams: vec![
                stream(0, StreamKind::Video, "h264", None),
                default,
                stream(2, StreamKind::Audio, "aac", Some("tam")),
                stream(3, StreamKind::Subtitle, "subrip", None),
                forced,
            ],
            ..Default::default()
        };
        let labels: Vec<String> = info
            .streams
            .iter()
            .map(|stream| {
                let (kind, what) = stream_label(&info, stream);
                format!("{kind}: {what}")
            })
            .collect();
        assert_eq!(
            labels,
            [
                "Video: H.264",
                "Audio 1: Stereo AAC Hindi · Default",
                "Audio 2: Stereo AAC Tamil",
                "Subtitle 1: SRT",
                "Subtitle 2: English Forced · SRT",
            ]
        );
    }

    #[test]
    fn what_could_not_be_read_is_named_by_kind() {
        let folder = |name: &str| Unread {
            path: PathBuf::from("/media").join(name),
            folder: true,
        };
        let item = Unread {
            path: PathBuf::from("/media/odd"),
            folder: false,
        };
        assert_eq!(unread_phrase(0, &[]), None);
        assert_eq!(unread_phrase(1, &[]).as_deref(), Some("1 couldn’t be read"));
        assert_eq!(
            unread_phrase(0, &[folder("Locked")]).as_deref(),
            Some("1 folder couldn’t be read")
        );
        assert_eq!(
            unread_phrase(1, &[folder("A"), folder("B")]).as_deref(),
            Some("1 video and 2 folders couldn’t be read")
        );
        assert_eq!(
            unread_phrase(2, &[folder("A"), item]).as_deref(),
            Some("2 videos, 1 folder and 1 item couldn’t be read")
        );
    }

    #[test]
    fn a_rename_reads_as_one_sentence() {
        assert_eq!(
            spoken_edit(
                "Audio 2, Stereo AAC Tamil",
                "www.site.io",
                "Stereo AAC",
                Some("Contains a web address")
            ),
            "Audio 2, Stereo AAC Tamil: “www.site.io” to “Stereo AAC”. Contains a web address."
        );
        assert_eq!(
            spoken_edit("Audio", "No name", "Mono AAC", None),
            "Audio: “No name” to “Mono AAC”."
        );
    }

    #[test]
    fn changes_are_counted_in_words() {
        assert_eq!(changes_label(2, 0, false), "Rename 2");
        assert_eq!(changes_label(0, 3, false), "Remove 3");
        assert_eq!(changes_label(2, 3, false), "Rename 2 · Remove 3");
        assert_eq!(changes_label(0, 0, true), "File name");
        assert_eq!(changes_label(1, 3, true), "File name · Rename 1 · Remove 3");
        let totals = |files, names, streams| Totals {
            files,
            names,
            streams,
            ..Totals::default()
        };
        assert_eq!(
            plan_note(totals(96, 12, 240)),
            "12 names to fix and 240 streams to remove in 96 videos."
        );
        assert_eq!(plan_note(totals(1, 0, 1)), "1 stream to remove in 1 video.");
        assert_eq!(plan_note(totals(2, 3, 0)), "3 names to fix in 2 videos.");
        let some = Totals {
            unticked: 285,
            ..totals(15, 0, 420)
        };
        assert_eq!(
            plan_note(some),
            "420 streams to remove in 15 videos. 285 more not ticked."
        );
        let renamed = Totals {
            renamed: 3,
            ..totals(6, 9, 12)
        };
        assert_eq!(
            plan_note(renamed),
            "9 names to fix, 12 streams to remove and 3 files to rename in 6 videos."
        );
        let only = Totals {
            renamed: 1,
            ..totals(1, 0, 0)
        };
        assert_eq!(plan_note(only), "1 file to rename in 1 video.");
    }

    fn facts(
        title: &'static str,
        year: Option<u16>,
        counts: Option<[usize; 3]>,
    ) -> SortFacts<'static> {
        SortFacts {
            title,
            place: title,
            year,
            counts: counts.map(|[video, audio, subtitle]| Counts {
                video,
                audio,
                subtitle,
                other: 0,
            }),
            changes: 0,
        }
    }

    /// The titles of `films` in the order `sort` puts them.
    fn sorted(films: &[SortFacts<'static>], sort: Sort, ascending: bool) -> Vec<&'static str> {
        let mut order: Vec<&SortFacts> = films.iter().collect();
        order.sort_by(|a, b| compare(a, b, sort, ascending));
        order.iter().map(|film| film.title).collect()
    }

    #[test]
    fn films_sort_by_every_column() {
        let films = [
            facts("Lucy", Some(2014), Some([1, 2, 9])),
            facts("Anjaan", Some(2014), Some([2, 1, 0])),
            facts("Kill", Some(2023), Some([1, 3, 2])),
            facts("Clip 10", None, Some([1, 1, 0])),
            facts("Clip 2", None, Some([1, 1, 0])),
            facts("Broken", Some(1999), None),
        ];
        assert_eq!(
            sorted(&films, Sort::Name, true),
            ["Anjaan", "Clip 2", "Clip 10", "Kill", "Lucy", "Broken"]
        );
        // A file that could not be read stays last either way.
        assert_eq!(
            sorted(&films, Sort::Name, false),
            ["Lucy", "Kill", "Clip 10", "Clip 2", "Anjaan", "Broken"]
        );
        // Within a year by name; films with no year after those with one.
        assert_eq!(
            sorted(&films, Sort::Year, true),
            ["Anjaan", "Lucy", "Kill", "Clip 2", "Clip 10", "Broken"]
        );
        assert_eq!(
            sorted(&films, Sort::Year, false),
            ["Kill", "Anjaan", "Lucy", "Clip 2", "Clip 10", "Broken"]
        );
        assert_eq!(sorted(&films, Sort::Streams, false)[..2], ["Lucy", "Kill"]);
        assert_eq!(sorted(&films, Sort::Video, false)[0], "Anjaan");
        assert_eq!(sorted(&films, Sort::Audio, false)[0], "Kill");
        assert_eq!(
            sorted(&films, Sort::Subtitles, false)[..2],
            ["Lucy", "Kill"]
        );
        assert!(Sort::Name.ascending_first() && !Sort::Subtitles.ascending_first());
    }

    #[test]
    fn columns_share_the_room_they_are_given() {
        let gaps = size::COLUMN_GAP * 5. + size::COLUMN_GAP_WIDE;
        for room in [px(620.), px(900.), px(1180.)] {
            let widths = column_widths(room);
            let used = widths.iter().fold(gaps, |sum, width| sum + *width);
            assert!(used <= room, "{used:?} of {room:?}");
            assert!(widths[0] >= size::CLEANUP_NAME_MIN);
            // Audio and subtitles have the most to say.
            assert!(widths[4] > widths[3] && widths[4] == widths[5]);
        }
        assert!(Column::Year.numeric() && !Column::Video.numeric());
    }
}
