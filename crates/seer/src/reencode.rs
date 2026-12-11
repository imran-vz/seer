//! Re-encode: every video under a folder, at any depth, in one table, with
//! what encoding it again would save and how long that would take. Shown
//! in a sheet over the window (`ui::Sheet`).
//!
//! Each row is a video: its name and year, its resolution, how its picture
//! is coded, its bit rate, its audio, its size, the size it would come to,
//! and how long the encode would take. The rules above the table apply to
//! every video (the size a picture is kept at, the encoder and its
//! quality); the filters beside them narrow the table by resolution, audio
//! format and channels. A video the rules would gain little from starts
//! unticked, with the reason, and only ticked videos are re-encoded.
//!
//! Re-encode hands the ticked videos to the re-encode queue (`jobs`), and
//! the sheet then shows only the job: its files in the order they are
//! done, each with its own progress and how it ended, under the job's bar.
//! Once it has ended, Show All Videos goes back to the table. Run in
//! Background (or Escape) closes the sheet and leaves the job running; the
//! window keeps the sheet as it was, and View › Show Re-encode (or Show
//! Videos in the activity popover) brings it back. A
//! sheet opened while a re-encode runs shows that one when it has videos
//! under the sheet's folder; otherwise the sheet is its own, and can be
//! cancelled.

use crate::browser::folder_name;
use crate::jobs::{Jobs, Kind as JobKind};
use crate::library::{Library, Probe, probe_one};
use crate::platform::{self, Command};
use crate::theme::{self, Theme, size, text};
use crate::ui::{self, Tip as _};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::prelude::*;
use gpui_kit::*;
use seer_core::audio::Rule as AudioRule;
use seer_core::format;
use seer_core::fs::natural_cmp;
use seer_core::job::{ItemStatus, Progress, Stage};
use seer_core::probe::MediaInfo;
use seer_core::reencode::{self, Options, Plan, Resolution, Skip, Sound};
use seer_core::titles::{self, Unread};
use seer_core::transcode::{Encoder, Quality, Recipe};
use std::cmp::Ordering as Order;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub enum ReencodeEvent {
    /// The person is finished with the sheet.
    Done,
    /// Run in Background: the sheet goes, its job runs on, and the sheet
    /// is kept as it is to be shown again.
    Background,
    /// The rules were changed; they are remembered for next time.
    Options(Options),
}

#[derive(PartialEq)]
enum FileState {
    /// As it was read; it can be ticked and re-encoded.
    Waiting,
    /// In the job, behind the file in hand.
    Queued,
    /// In hand, this far through, in whole percent.
    Encoding(u8),
    /// Swapped in; being read again.
    Reading,
    /// Re-encoded: this many bytes smaller, in this long when the encode
    /// was timed (not when an earlier run did it).
    Saved {
        bytes: u64,
        took: Option<Duration>,
    },
    /// Left as it was on purpose: it would not have come out smaller.
    NotSmaller,
    Failed(SharedString),
    /// The scan could not read the file.
    Unreadable,
    /// Another job has the file in hand.
    Elsewhere,
}

/// One video under the folder.
struct Video {
    path: PathBuf,
    /// Where it is below the folder: "2014/Anjaan (2014)/Anjaan (2014).mkv".
    place: SharedString,
    title: SharedString,
    year: Option<u16>,
    /// `None` when the file could not be read.
    info: Option<Arc<MediaInfo>>,
    /// Its size on disk.
    size: u64,
    /// What it is sorted and filtered by, read once.
    facts: Facts,
    /// What the options in force propose for it.
    plan: Option<Plan>,
    state: FileState,
}

/// What a video is shown, sorted and filtered by.
#[derive(Default)]
struct Facts {
    /// "4K", "1440p".
    resolution: SharedString,
    pixels: u64,
    /// "HEVC 10-bit HDR".
    video: SharedString,
    /// Bits a second, the whole file.
    bit_rate: u64,
    /// "7.1 DTS-HD MA · 5.1 AC-3".
    audio: SharedString,
    sound: Sound,
    formats: Vec<&'static str>,
    channels: Vec<u32>,
}

impl Video {
    fn new(
        path: PathBuf,
        root: &std::path::Path,
        size: u64,
        probe: Probe,
        options: &Options,
    ) -> Video {
        let film = seer_core::cleanup::film(&path);
        let place = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let mut video = Video {
            path,
            place: place.into(),
            title: film.title.into(),
            year: film.year,
            info: None,
            size,
            facts: Facts::default(),
            plan: None,
            state: FileState::Unreadable,
        };
        video.read(size, probe, options);
        video
    }

    /// It was renamed or moved to `path`, under the sheet's `root`: the
    /// same file, named anew.
    fn moved(&mut self, path: PathBuf, root: &std::path::Path) {
        let film = seer_core::cleanup::film(&path);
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

    /// Takes in what a probe found: now, or again after a re-encode. The
    /// state is the caller's to set after a re-encode.
    fn read(&mut self, size: u64, probe: Probe, options: &Options) {
        self.size = size;
        match probe {
            Probe::Ready(info) => {
                let picture = info.primary_video();
                self.facts = Facts {
                    resolution: picture
                        .and_then(|video| format::video_size(video.width, video.height))
                        .unwrap_or_default()
                        .into(),
                    pixels: reencode::picture_size(&info),
                    video: reencode::video_label(&info).unwrap_or_default().into(),
                    bit_rate: match info.duration > 0. {
                        true => (size as f64 * 8. / info.duration) as u64,
                        false => info.bit_rate,
                    },
                    audio: reencode::audio_labels(&info).join(" · ").into(),
                    sound: Sound::of(&info),
                    formats: reencode::audio_formats(&info)
                        .into_iter()
                        .filter_map(known_format)
                        .collect(),
                    channels: reencode::channel_counts(&info),
                };
                self.plan = Some(reencode::plan(&info, size, options));
                self.info = Some(info);
                self.state = FileState::Waiting;
            }
            _ => {
                self.info = None;
                self.facts = Facts::default();
                self.plan = None;
                self.state = FileState::Unreadable;
            }
        }
    }

    /// Whether it can still be ticked and re-encoded.
    fn open(&self) -> bool {
        matches!(
            self.state,
            FileState::Waiting | FileState::Failed(_) | FileState::NotSmaller
        )
    }

    /// What the encoder would be given, when the file may be re-encoded
    /// at all.
    fn recipe(&self) -> Option<Recipe> {
        let plan = self.plan.as_ref()?;
        match plan.skip {
            Some(skip) if !skip.can_override() => None,
            _ => plan.recipe,
        }
    }
}

/// Whether a job rewriting `files` has any video under `root`: a sheet on
/// `root` shows that job.
fn reaches(root: &std::path::Path, files: &[PathBuf]) -> bool {
    files.iter().any(|file| file.starts_with(root))
}

/// The audio formats the table can be narrowed to, as the engine names
/// them and as they are shown, lossless first.
const FORMATS: [(&str, &str); 10] = [
    ("truehd", "TrueHD"),
    ("dts-hd", "DTS-HD"),
    ("flac", "FLAC"),
    ("pcm", "PCM"),
    ("dts", "DTS"),
    ("eac3", "E-AC-3"),
    ("ac3", "AC-3"),
    ("aac", "AAC"),
    ("opus", "Opus"),
    ("mp3", "MP3"),
];

/// The engine's name for an audio format, when it is one the filter lists.
fn known_format(format: &str) -> Option<&'static str> {
    FORMATS
        .iter()
        .find(|(name, _)| *name == format)
        .map(|(name, _)| *name)
}

/// The resolutions the table can be narrowed to, largest first: the
/// fewest pixels a picture of each has. A cropped film counts as the
/// resolution it is as wide as.
const RESOLUTIONS: [&str; 4] = ["4K", "1440p", "1080p", "720p"];

/// The channel layouts the table can be narrowed to.
const LAYOUTS: [(u32, &str); 3] = [(8, "7.1"), (6, "5.1"), (2, "Stereo")];

/// One choice of a filter's control.
#[derive(Clone, Copy, PartialEq)]
enum Choice {
    Any,
    Named(&'static str),
    Count(u32),
}

impl Choice {
    fn name(self) -> Option<&'static str> {
        match self {
            Choice::Named(name) => Some(name),
            _ => None,
        }
    }

    fn count(self) -> Option<u32> {
        match self {
            Choice::Count(count) => Some(count),
            _ => None,
        }
    }
}

/// What narrows the table. `None` leaves a column unfiltered.
#[derive(Clone, Copy, Default, PartialEq)]
struct Filter {
    resolution: Option<&'static str>,
    format: Option<&'static str>,
    channels: Option<u32>,
}

impl Filter {
    fn admits(&self, facts: &Facts) -> bool {
        self.resolution
            .is_none_or(|resolution| facts.resolution.as_ref() == resolution)
            && self
                .format
                .is_none_or(|format| facts.formats.contains(&format))
            && self
                .channels
                .is_none_or(|channels| facts.channels.contains(&channels))
    }
}

/// What Re-encode would do across the folder.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Totals {
    files: usize,
    /// Bytes the ticked files are estimated to come out smaller by.
    saved: u64,
    /// Seconds their encodes are estimated to take.
    seconds: u64,
    /// Ticked files with no estimate, which the two sums leave out.
    unknown: usize,
    /// Ticked files with no room in the working folder: written beside
    /// their originals.
    beside: usize,
}

/// The job the sheet is showing, and the file each of its items is.
struct Run {
    id: usize,
    progress: Arc<Progress>,
    /// The table's file for each of the job's items, where it has one.
    items: Vec<Option<usize>>,
    /// The file each item changes, to place videos read after it began.
    paths: Vec<PathBuf>,
    /// Items whose end has been taken in.
    settled: HashSet<usize>,
    running: bool,
    /// How far the job was, in thousandths, and whether it was paused,
    /// when last drawn: the sheet is drawn again when either moves.
    shown: (u32, bool, bool),
}

#[derive(Clone, Copy)]
enum Row {
    File(usize),
    /// A folder or item the scan could not look into.
    Unread(usize),
    /// An item of the job the sheet shows, by its place in the job.
    Job(usize),
}

/// The columns of the job's own table: fewer than the picker's, and none
/// sorts, since the files are listed in the order they are done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum JobColumn {
    Name,
    Resolution,
    Size,
    After,
    Progress,
}

const JOB_COLUMNS: [JobColumn; 5] = [
    JobColumn::Name,
    JobColumn::Resolution,
    JobColumn::Size,
    JobColumn::After,
    JobColumn::Progress,
];

impl JobColumn {
    fn title(self) -> &'static str {
        match self {
            JobColumn::Name => "Name",
            JobColumn::Resolution => "Resolution",
            JobColumn::Size => "Size",
            JobColumn::After => "After",
            JobColumn::Progress => "Progress",
        }
    }

    fn numeric(self) -> bool {
        self == JobColumn::Size
    }

    fn gap(self) -> Pixels {
        match self {
            JobColumn::Name => px(0.),
            JobColumn::After => size::COLUMN_GAP_WIDE,
            _ => size::COLUMN_GAP,
        }
    }
}

/// The width of each of the job's columns in a table `room` wide: Name
/// takes what the measured columns leave, never under its floor.
fn job_widths(room: Pixels) -> [Pixels; 5] {
    let gaps = JOB_COLUMNS
        .iter()
        .fold(px(0.), |sum, column| sum + column.gap());
    let fixed = size::REENCODE_RESOLUTION
        + size::REENCODE_MEASURE
        + size::REENCODE_AFTER
        + size::REENCODE_PROGRESS;
    let name = (room - gaps - fixed).max(size::CLEANUP_NAME_MIN).floor();
    JOB_COLUMNS.map(|column| match column {
        JobColumn::Name => name,
        JobColumn::Resolution => size::REENCODE_RESOLUTION,
        JobColumn::Size => size::REENCODE_MEASURE,
        JobColumn::After => size::REENCODE_AFTER,
        JobColumn::Progress => size::REENCODE_PROGRESS,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Column {
    Name,
    Year,
    Resolution,
    Video,
    BitRate,
    Audio,
    Size,
    After,
    Status,
}

const COLUMNS: [Column; 9] = [
    Column::Name,
    Column::Year,
    Column::Resolution,
    Column::Video,
    Column::BitRate,
    Column::Audio,
    Column::Size,
    Column::After,
    Column::Status,
];

impl Column {
    fn title(self) -> &'static str {
        match self {
            Column::Name => "Name",
            Column::Year => "Year",
            Column::Resolution => "Resolution",
            Column::Video => "Video",
            Column::BitRate => "Bit Rate",
            Column::Audio => "Audio",
            Column::Size => "Size",
            Column::After => "After",
            Column::Status => "Time",
        }
    }

    /// The order a first click gives: names and years from the start,
    /// everything measured from the most.
    fn ascending_first(self) -> bool {
        matches!(self, Column::Name | Column::Year)
    }

    /// Right-aligned, as a column of numbers is.
    fn numeric(self) -> bool {
        matches!(self, Column::Year | Column::BitRate | Column::Size)
    }

    /// The gap before it: wider before a left-aligned column that follows
    /// a numeric one.
    fn gap(self) -> Pixels {
        match self {
            Column::Name => px(0.),
            Column::Resolution | Column::Audio | Column::After => size::COLUMN_GAP_WIDE,
            _ => size::COLUMN_GAP,
        }
    }
}

/// The width of each column in a table `room` wide: the measured columns
/// as their tokens say, and what is left shared out to Name (four parts),
/// Video (two) and Audio (three), Name never under its floor.
fn column_widths(room: Pixels) -> [Pixels; 9] {
    let gaps = COLUMNS
        .iter()
        .fold(px(0.), |sum, column| sum + column.gap());
    let fixed = size::CLEANUP_YEAR
        + size::REENCODE_RESOLUTION
        + size::REENCODE_MEASURE * 2.
        + size::REENCODE_AFTER
        + size::REENCODE_STATUS;
    let part = ((room - gaps - fixed) / 9.).max(size::CLEANUP_NAME_MIN / 4.);
    COLUMNS.map(|column| match column {
        Column::Name => (part * 4.).floor(),
        Column::Year => size::CLEANUP_YEAR,
        Column::Resolution => size::REENCODE_RESOLUTION,
        Column::Video => (part * 2.).floor(),
        Column::BitRate | Column::Size => size::REENCODE_MEASURE,
        Column::Audio => (part * 3.).floor(),
        Column::After => size::REENCODE_AFTER,
        Column::Status => size::REENCODE_STATUS,
    })
}

/// What a video is sorted by.
struct SortFacts<'a> {
    title: &'a str,
    place: &'a str,
    year: Option<u16>,
    readable: bool,
    pixels: u64,
    video: &'a str,
    bit_rate: u64,
    sound: Sound,
    size: u64,
    saved: Option<u64>,
    seconds: Option<u64>,
}

/// The order of two videos under `sort`. Unreadable files come last, and
/// videos with no year, no estimate or no time after those with one,
/// whichever way the sort runs; ties go by name, then by where the file is.
fn compare(a: &SortFacts, b: &SortFacts, sort: Column, ascending: bool) -> Order {
    let by_name = || natural_cmp(a.title, b.title).then_with(|| natural_cmp(a.place, b.place));
    let directed = |order: Order| if ascending { order } else { order.reverse() };
    if !(a.readable && b.readable) {
        return b.readable.cmp(&a.readable).then_with(by_name);
    }
    // Those with a value in order, then those without.
    fn known<T: Ord>(a: Option<T>, b: Option<T>, directed: impl Fn(Order) -> Order) -> Order {
        match (a, b) {
            (Some(a), Some(b)) => directed(a.cmp(&b)),
            (a, b) => b.is_some().cmp(&a.is_some()),
        }
    }
    let key = match sort {
        Column::Name => return directed(by_name()),
        Column::Year => known(a.year, b.year, directed),
        Column::Resolution => directed(a.pixels.cmp(&b.pixels)),
        Column::Video => directed(natural_cmp(a.video, b.video)),
        Column::BitRate => directed(a.bit_rate.cmp(&b.bit_rate)),
        Column::Audio => directed(a.sound.cmp(&b.sound)),
        Column::Size => directed(a.size.cmp(&b.size)),
        Column::After => known(a.saved, b.saved, directed),
        Column::Status => known(a.seconds, b.seconds, directed),
    };
    key.then_with(by_name)
}

/// Which videos the table lists.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Show {
    All,
    /// Only those worth re-encoding, ticked, under way or done.
    Worth,
}

pub struct Reencode {
    root: PathBuf,
    options: Options,
    /// Every video found, in the order found. Indexes never change: ticks
    /// and a running job refer to them.
    files: Vec<Video>,
    unread: Vec<Unread>,
    /// The files the table lists, in its order.
    order: Vec<usize>,
    rows: Vec<Row>,
    /// Videos ticked or unticked by hand; the rest follow their plan.
    ticks: HashMap<usize, bool>,
    /// The video whose tick was last clicked: where a Shift-click's run
    /// starts.
    tick_anchor: Option<usize>,
    sort: (Column, bool),
    show: Show,
    filter: Filter,
    checked: usize,
    total: Option<usize>,
    deep: bool,
    scanning: bool,
    /// Room in the working folder beyond its reserve, measured with the
    /// scan. `None` until then.
    room: Option<u64>,
    /// What the estimates of how long an encode takes are multiplied by:
    /// how the chosen encoder's latest files kept to theirs (`Jobs::learned`).
    speed: f64,
    /// Re-encode was pressed, and the job has not appeared yet.
    asked: bool,
    run: Option<Run>,
    cancel: Arc<AtomicBool>,
    scan: Option<Task<()>>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
}

impl EventEmitter<ReencodeEvent> for Reencode {}

impl Drop for Reencode {
    /// A sheet kept in the background is let go of when another takes its
    /// place: its scan, if still going, stops.
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Focusable for Reencode {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Reencode {
    pub fn new(root: PathBuf, options: Options, cx: &mut Context<Self>) -> Self {
        let mut this = Reencode {
            root,
            options,
            files: Vec::new(),
            unread: Vec::new(),
            order: Vec::new(),
            rows: Vec::new(),
            ticks: HashMap::new(),
            tick_anchor: None,
            // Where there is most to gain comes first.
            sort: (Column::After, false),
            show: Show::All,
            filter: Filter::default(),
            checked: 0,
            total: None,
            deep: false,
            scanning: true,
            room: None,
            speed: Jobs::global(cx).read(cx).learned(options.encoder),
            asked: false,
            run: None,
            cancel: Arc::new(AtomicBool::new(false)),
            scan: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
        };
        // Jobs report several times a second while any runs; the sheet is
        // drawn again only when something it shows has changed.
        cx.observe(&Jobs::global(cx), |this, _, cx| {
            let relearned = this.relearn(cx);
            if this.sync(cx) || relearned {
                cx.notify();
            }
        })
        .detach();
        this.start_scan(cx);
        this
    }

    /// The folder whose videos the sheet lists.
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// Whether the re-encode the sheet shows is still running.
    pub fn running(&self, cx: &App) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| Jobs::global(cx).read(cx).is_running(run.id))
    }

    /// Whether the job the sheet shows is running.
    fn applying(&self) -> bool {
        self.asked || self.run.as_ref().is_some_and(|run| run.running)
    }

    /// Whether video `f` can be ticked.
    fn choosable(&self, f: usize) -> bool {
        let file = &self.files[f];
        file.open() && file.recipe().is_some()
    }

    /// Whether video `f` is ticked: by hand, or else because it is worth
    /// doing.
    fn chosen(&self, f: usize) -> bool {
        self.choosable(f)
            && self.ticks.get(&f).copied().unwrap_or_else(|| {
                // What has been tried and left is not tried again unasked.
                self.files[f].state == FileState::Waiting
                    && self.files[f].plan.is_some_and(|plan| plan.proposed())
            })
    }

    fn all_chosen(&self) -> bool {
        let mut choosable = self.order.iter().filter(|f| self.choosable(**f)).peekable();
        choosable.peek().is_some() && choosable.all(|f| self.chosen(*f))
    }

    /// Ticks every listed video, or unticks them all when they already are.
    fn choose_all(&mut self, cx: &mut Context<Self>) {
        if self.applying() {
            return;
        }
        let chosen = !self.all_chosen();
        for &f in &self.order {
            self.ticks.insert(f, chosen);
        }
        cx.notify();
    }

    /// Ticks or unticks video `f`. With Shift held (`run`), every video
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
                    self.ticks.insert(self.order[at], on);
                }
            }
            None => drop(self.ticks.insert(f, on)),
        }
        self.tick_anchor = Some(f);
        cx.notify();
    }

    /// Takes up what the encodes done lately say of how long the chosen
    /// encoder takes. Says whether that changed.
    fn relearn(&mut self, cx: &App) -> bool {
        let speed = Jobs::global(cx).read(cx).learned(self.options.encoder);
        let changed = speed != self.speed;
        self.speed = speed;
        changed
    }

    /// About how long the encode `estimate` is of would take: the estimate
    /// as the encodes done lately have been keeping to theirs.
    fn seconds(&self, estimate: reencode::Estimate) -> u64 {
        (estimate.seconds as f64 * self.speed).round() as u64
    }

    /// What Re-encode would do now: the ticked videos, listed or not.
    fn totals(&self) -> Totals {
        let mut totals = Totals::default();
        for f in (0..self.files.len()).filter(|f| self.chosen(*f)) {
            let file = &self.files[f];
            totals.files += 1;
            match file.plan.and_then(|plan| plan.estimate) {
                Some(estimate) => {
                    totals.saved += estimate.saved;
                    totals.seconds += self.seconds(estimate);
                }
                None => totals.unknown += 1,
            }
            if self.room.is_some_and(|room| file.size > room) {
                totals.beside += 1;
            }
        }
        totals
    }

    /// Brings each file's state up to date with the jobs: the re-encode,
    /// whoever started it, and any other job that has one of the files.
    /// A file that has been swapped in is read again. Says whether
    /// anything changed.
    fn sync(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        let mut reread = Vec::new();
        {
            let jobs = Jobs::global(cx);
            let jobs = jobs.read(cx);
            // Take up the re-encode that is running: the one just asked
            // for, or one that was running when the sheet opened and has
            // videos under this folder. One wholly elsewhere is not this
            // sheet's to show, hold or stop.
            let current = jobs.reencoding();
            if let Some(job) = current.filter(|job| {
                self.run.as_ref().is_none_or(|run| run.id != job.id)
                    && (self.asked || reaches(&self.root, &job.files))
            }) {
                let index: HashMap<&std::path::Path, usize> = self
                    .files
                    .iter()
                    .enumerate()
                    .map(|(f, file)| (file.path.as_path(), f))
                    .collect();
                self.run = Some(Run {
                    id: job.id,
                    progress: job.progress.clone(),
                    items: job
                        .files
                        .iter()
                        .map(|path| index.get(path.as_path()).copied())
                        .collect(),
                    paths: job.files.clone(),
                    settled: HashSet::new(),
                    running: true,
                    shown: (0, false, false),
                });
                self.asked = false;
                // The sheet now lists only the job's files.
                self.rebuild_rows();
                self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
                changed = true;
            }
            if self.asked && current.is_none() && jobs.can_reencode() {
                // Nothing came of it: every file was taken, or none could
                // be queued.
                self.asked = false;
                changed = true;
            }
            if let Some(run) = &mut self.run {
                // Files the job followed to where they were renamed or
                // moved: the same files, named anew.
                let now: Vec<PathBuf> = jobs
                    .running()
                    .iter()
                    .find(|job| job.id == run.id)
                    .map(|job| job.files.clone())
                    .unwrap_or_default();
                for (at, path) in now.into_iter().enumerate() {
                    if run.paths.get(at).is_none_or(|was| *was == path) {
                        continue;
                    }
                    match run.items[at] {
                        Some(f) => self.files[f].moved(path.clone(), &self.root),
                        // Read under its new name before the job said so.
                        None => {
                            run.items[at] = self.files.iter().position(|file| file.path == path)
                        }
                    }
                    run.paths[at] = path;
                    changed = true;
                }
                let running = jobs.is_running(run.id);
                changed |= run.running != running;
                run.running = running;
                let job = jobs.reencoding().filter(|job| job.id == run.id);
                let shown = (
                    (run.progress.fraction() * 1000.) as u32,
                    job.is_some_and(|job| job.paused()),
                    job.is_some_and(|job| job.finishing()),
                );
                changed |= run.shown != shown;
                run.shown = shown;
                let items = run.progress.items(0, run.items.len());
                for (at, (f, item)) in run.items.iter().zip(items).enumerate() {
                    let Some(f) = *f else { continue };
                    if run.settled.contains(&at) {
                        continue;
                    }
                    let file = &mut self.files[f];
                    let (state, settled) = match item.stage {
                        Stage::Active if running => (
                            FileState::Encoding(match item.bytes_total {
                                0 => 0,
                                total => (item.bytes_done.min(total) * 100 / total) as u8,
                            }),
                            false,
                        ),
                        Stage::Waiting if running => (FileState::Queued, false),
                        // Stopped before it was done: as it was.
                        Stage::Waiting | Stage::Active => (FileState::Waiting, true),
                        Stage::Skipped => (FileState::NotSmaller, true),
                        Stage::Done => {
                            reread.push((f, item.took));
                            (FileState::Reading, true)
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
                .flat_map(|run| run.items.iter().flatten().copied())
                .collect();
            let taken: HashSet<&std::path::Path> = jobs
                .running()
                .iter()
                .flat_map(|job| job.files.iter().map(PathBuf::as_path))
                .collect();
            for (f, file) in self.files.iter_mut().enumerate() {
                let elsewhere = !ours.contains(&f) && taken.contains(file.path.as_path());
                if elsewhere && file.open() {
                    file.state = FileState::Elsewhere;
                    changed = true;
                } else if !elsewhere && file.state == FileState::Elsewhere {
                    file.state = FileState::Reading;
                    reread.push((f, None));
                    changed = true;
                }
            }
        }
        for (f, took) in reread {
            self.read_again(f, took, cx);
        }
        changed
    }

    /// Reads file `f` afresh once it has been swapped in or let go of by
    /// another job, and says what a re-encode saved and how long it took.
    fn read_again(&mut self, f: usize, took: Option<Duration>, cx: &mut Context<Self>) {
        let path = self.files[f].path.clone();
        let before = self.files[f].size;
        let cache = Library::global(cx).read(cx).cache();
        cx.spawn(async move |this, cx| {
            let (size, probe) = cx
                .background_spawn(async move {
                    let size = std::fs::metadata(&path).map_or(0, |meta| meta.len());
                    (size, probe_one(&path, cache.as_deref()))
                })
                .await;
            this.update(cx, |this, cx| {
                let options = this.options;
                let reencoded = this
                    .run
                    .as_ref()
                    .is_some_and(|run| run.items.contains(&Some(f)));
                this.ticks.remove(&f);
                let file = &mut this.files[f];
                file.read(size, probe, &options);
                if reencoded && file.info.is_some() && size < before {
                    file.state = FileState::Saved {
                        bytes: before - size,
                        took,
                    };
                }
                this.rebuild_rows();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        let (root, cancel) = (self.root.clone(), self.cancel.clone());
        let cache = Library::global(cx).read(cx).cache();
        let workplace = Jobs::global(cx).read(cx).workplace().clone();
        self.scan = Some(cx.spawn(async move |this, cx| {
            let walk = (root.clone(), cancel.clone());
            let (found, room) = cx
                .background_spawn(async move {
                    std::fs::create_dir_all(&workplace.folder).ok();
                    let room = seer_core::volume::free(&workplace.folder)
                        .map_or(0, |free| free.saturating_sub(workplace.reserve));
                    (titles::video_files(&walk.0, &walk.1), room)
                })
                .await;
            let paths = found.files;
            if this
                .update(cx, |this, cx| {
                    this.room = Some(room);
                    this.total = Some(paths.len());
                    this.deep = paths.iter().any(|path| path.parent() != Some(&root))
                        || found.unread.iter().any(|place| place.path != root);
                    this.unread = found.unread;
                    this.rebuild_rows();
                    cx.notify();
                })
                .is_err()
            {
                return;
            }

            for batch in paths.chunks(8) {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let (batch, cache) = (batch.to_vec(), cache.clone());
                let read = cx
                    .background_spawn(async move {
                        batch
                            .into_iter()
                            .map(|path| {
                                let size = std::fs::metadata(&path).map_or(0, |meta| meta.len());
                                let probe = probe_one(&path, cache.as_deref());
                                (path, size, probe)
                            })
                            .collect::<Vec<_>>()
                    })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    this.checked += read.len();
                    let options = this.options;
                    for (path, size, probe) in read {
                        // A video in the re-encode being shown is its item.
                        if let Some(run) = &mut this.run
                            && let Some(at) = run.paths.iter().position(|taken| *taken == path)
                        {
                            run.items[at] = Some(this.files.len());
                        }
                        let video = Video::new(path, &this.root, size, probe, &options);
                        this.files.push(video);
                    }
                    this.sync(cx);
                    this.resort();
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.scanning = false;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Whether the table lists file `f` under the filters in force.
    fn listed(&self, f: usize) -> bool {
        let file = &self.files[f];
        if file.info.is_none() {
            // Nothing to filter an unreadable file by; it is listed with
            // everything, so it is not lost.
            return self.show == Show::All && self.filter == Filter::default();
        }
        if !self.filter.admits(&file.facts) {
            return false;
        }
        match self.show {
            Show::All => true,
            Show::Worth => self.chosen(f) || !matches!(file.state, FileState::Waiting),
        }
    }

    /// Works out which files the table lists and in what order, then its
    /// rows. Called when files arrive and when the sort, a filter or the
    /// rules change; never for a tick, so a row does not move under the
    /// pointer.
    fn resort(&mut self) {
        let (sort, ascending) = self.sort;
        let mut order: Vec<usize> = (0..self.files.len()).filter(|f| self.listed(*f)).collect();
        let facts: HashMap<usize, SortFacts> = order
            .iter()
            .map(|&f| {
                let file = &self.files[f];
                let estimate = file.plan.and_then(|plan| plan.estimate);
                let facts = SortFacts {
                    title: &file.title,
                    place: &file.place,
                    year: file.year,
                    readable: file.info.is_some(),
                    pixels: file.facts.pixels,
                    video: &file.facts.video,
                    bit_rate: file.facts.bit_rate,
                    sound: file.facts.sound,
                    size: file.size,
                    saved: estimate.map(|estimate| estimate.saved),
                    seconds: estimate.map(|estimate| estimate.seconds),
                };
                (f, facts)
            })
            .collect();
        order.sort_by(|a, b| compare(&facts[a], &facts[b], sort, ascending));
        drop(facts);
        self.order = order;
        self.rebuild_rows();
    }

    fn rebuild_rows(&mut self) {
        if let Some(run) = &self.run {
            self.rows = (0..run.items.len()).map(Row::Job).collect();
            return;
        }
        let mut rows: Vec<Row> = self.order.iter().map(|f| Row::File(*f)).collect();
        if self.show == Show::All && self.filter == Filter::default() {
            rows.extend((0..self.unread.len()).map(Row::Unread));
        }
        self.rows = rows;
    }

    fn set_sort(&mut self, sort: Column, cx: &mut Context<Self>) {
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

    fn set_filter(&mut self, filter: Filter, cx: &mut Context<Self>) {
        self.filter = filter;
        self.resort();
        self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
        cx.notify();
    }

    /// Changes the rules: every file is planned anew. Ticks made by hand
    /// stay. Not while a re-encode runs.
    fn set_options(&mut self, options: Options, cx: &mut Context<Self>) {
        if self.applying() || options == self.options {
            return;
        }
        self.options = options;
        for file in &mut self.files {
            if let Some(info) = &file.info {
                file.plan = Some(reencode::plan(info, file.size, &options));
            }
        }
        self.relearn(cx);
        self.resort();
        cx.emit(ReencodeEvent::Options(options));
        cx.notify();
    }

    fn unreadable(&self) -> usize {
        self.files.iter().filter(|file| file.info.is_none()).count()
    }

    /// Hands the ticked videos to the re-encode queue, in the table's
    /// order, then any the filters hide. The sheet shows the job while it
    /// is open; closing the sheet leaves it running.
    fn apply(&mut self, cx: &mut Context<Self>) {
        // The table is approved whole: not while rows can still arrive.
        if self.applying() || self.scanning {
            return;
        }
        let listed: HashSet<usize> = self.order.iter().copied().collect();
        let rest = (0..self.files.len()).filter(|f| !listed.contains(f));
        let files: Vec<(PathBuf, Recipe)> = self
            .order
            .iter()
            .copied()
            .chain(rest)
            .filter(|f| self.chosen(*f))
            .filter_map(|f| Some((self.files[f].path.clone(), self.files[f].recipe()?)))
            .collect();
        if files.is_empty() {
            return;
        }
        let jobs = Jobs::global(cx);
        if !jobs.read(cx).can_reencode() {
            return;
        }
        self.asked = true;
        jobs.update(cx, |jobs, cx| jobs.reencode(files, cx));
        cx.notify();
    }

    /// Stops the re-encode; the file in hand is left as it was.
    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = self.run.as_ref().filter(|run| run.running) {
            let id = run.id;
            Jobs::global(cx).update(cx, |jobs, cx| jobs.cancel(id, cx));
        }
    }

    /// Pauses the re-encode, or lets it go on.
    fn pause(&mut self, paused: bool, cx: &mut Context<Self>) {
        if let Some(run) = self.run.as_ref().filter(|run| run.running) {
            let id = run.id;
            Jobs::global(cx).update(cx, |jobs, cx| jobs.set_paused(id, paused, cx));
        }
    }

    /// Tells the re-encode to end once the file in hand is done, or to
    /// carry on after all.
    fn finish(&mut self, finishing: bool, cx: &mut Context<Self>) {
        if let Some(run) = self.run.as_ref().filter(|run| run.running) {
            let id = run.id;
            Jobs::global(cx).update(cx, |jobs, cx| jobs.set_finishing(id, finishing, cx));
        }
    }

    /// Goes back from a job that has ended to every video under the
    /// folder, to choose more.
    fn leave_job(&mut self, cx: &mut Context<Self>) {
        if self.run.as_ref().is_some_and(|run| run.running) {
            return;
        }
        self.run = None;
        self.resort();
        self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
        cx.notify();
    }

    /// Closes the sheet. A re-encode that is running carries on in the
    /// background, followed in the status bar, and the sheet is kept as it
    /// is, its scan still going, to be shown again.
    fn close(&mut self, cx: &mut Context<Self>) {
        if self.running(cx) {
            cx.emit(ReencodeEvent::Background);
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        cx.emit(ReencodeEvent::Done);
    }

    /// What Return does in the compact sheet (a scan that found nothing):
    /// close it. Hours of encoding are never one stray keystroke away.
    fn confirm(&mut self, cx: &mut Context<Self>) {
        if !self.scanning {
            self.close(cx);
        }
    }

    fn scroll_by(&mut self, rows: isize, cx: &mut Context<Self>) {
        let last = self.rows.len().saturating_sub(1);
        let offset = self.scroll.0.borrow().base_handle.offset().y;
        let top = (-offset / size::ROW).round() as isize;
        let to = (top + rows).clamp(0, last as isize) as usize;
        self.scroll.scroll_to_item_strict(to, ScrollStrategy::Top);
        cx.notify();
    }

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

    /// The line under the sheet's title: what was read and what the
    /// filters leave of it.
    fn status(&self) -> String {
        let folder = folder_name(&self.root);
        if let Some(run) = &self.run {
            let items = run.progress.items(0, run.items.len());
            let size: u64 = items.iter().map(|item| item.bytes_total).sum();
            let verb = match run.running {
                true => "Re-encoding",
                false => "Re-encode of",
            };
            return format!("{verb} {} · {}", videos(items.len()), format::size(size));
        }
        let deep = if self.deep {
            ", including subfolders"
        } else {
            ""
        };
        let unreadable = self.unreadable() + self.unread.len();
        let unread = (unreadable > 0).then(|| format!("{unreadable} couldn’t be read"));
        let total_size: u64 = self.files.iter().map(|file| file.size).sum();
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
            (false, _) if self.checked == 0 => {
                format!("There are no videos in “{folder}” or its subfolders.")
            }
            (false, _) => line(vec![
                Some(format!("{} in “{folder}”{deep}", videos(self.checked))),
                Some(format::size(total_size)),
                (self.order.len() < self.files.len())
                    .then(|| format!("{} listed", self.order.len())),
                unread,
            ]),
        }
    }

    /// The rules and the filters, above the table. Each is one tab stop.
    fn render_options(&self, cx: &mut Context<Self>) -> Div {
        let t = Theme::of(cx).clone();
        let options = self.options;
        let this = cx.entity().downgrade();
        let set = {
            let this = this.clone();
            move |change: fn(&mut Options, u8)| {
                let this = this.clone();
                move |value: u8, _: &mut Window, cx: &mut App| {
                    this.update(cx, |this, cx| {
                        let mut options = this.options;
                        change(&mut options, value);
                        this.set_options(options, cx);
                    })
                    .ok();
                }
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
        let resolution = ui::segmented(
            "reencode-resolution",
            &[(0u8, "Keep"), (1, "1440p"), (2, "1080p")],
            match options.resolution {
                Resolution::Keep => 0,
                Resolution::P1440 => 1,
                Resolution::P1080 => 2,
            },
            set(|options, value| {
                options.resolution = match value {
                    0 => Resolution::Keep,
                    1 => Resolution::P1440,
                    _ => Resolution::P1080,
                }
            }),
            cx,
        );
        let encoder = ui::segmented(
            "reencode-encoder",
            &[(0u8, "Fast"), (1, "Smallest")],
            match options.encoder {
                Encoder::Fast => 0,
                Encoder::Smallest => 1,
            },
            set(|options, value| {
                options.encoder = match value {
                    0 => Encoder::Fast,
                    _ => Encoder::Smallest,
                }
            }),
            cx,
        );
        let quality = ui::segmented(
            "reencode-quality",
            &[(0u8, "Smaller"), (1, "Balanced"), (2, "Higher")],
            match options.quality {
                Quality::Smaller => 0,
                Quality::Balanced => 1,
                Quality::Higher => 2,
            },
            set(|options, value| {
                options.quality = match value {
                    0 => Quality::Smaller,
                    1 => Quality::Balanced,
                    _ => Quality::Higher,
                }
            }),
            cx,
        );

        let audio = ui::segmented(
            "reencode-audio",
            &[
                (AudioRule::Keep, "Keep"),
                (AudioRule::ShrinkLossless, "Shrink Lossless"),
                (AudioRule::FoldSurround, "7.1 to 5.1"),
            ],
            options.audio,
            {
                let this = this.clone();
                move |rule, _: &mut Window, cx: &mut App| {
                    this.update(cx, |this, cx| {
                        let options = Options {
                            audio: rule,
                            ..this.options
                        };
                        this.set_options(options, cx);
                    })
                    .ok();
                }
            },
            cx,
        );

        // Each filter lists what the folder holds, after "Any".
        let filter = self.filter;
        let narrow = |change: fn(&mut Filter, Choice)| {
            let this = this.clone();
            move |choice: Choice, _: &mut Window, cx: &mut App| {
                this.update(cx, |this, cx| {
                    let mut filter = this.filter;
                    change(&mut filter, choice);
                    this.set_filter(filter, cx);
                })
                .ok();
            }
        };
        let held =
            |holds: &dyn Fn(&Facts) -> bool| self.files.iter().any(|file| holds(&file.facts));
        let any = std::iter::once((Choice::Any, "Any"));
        let resolutions: Vec<(Choice, &'static str)> = any
            .clone()
            .chain(
                RESOLUTIONS
                    .into_iter()
                    .filter(|name| held(&|facts| facts.resolution.as_ref() == *name))
                    .map(|name| (Choice::Named(name), name)),
            )
            .collect();
        let formats: Vec<(Choice, &'static str)> = any
            .clone()
            .chain(
                FORMATS
                    .into_iter()
                    .filter(|(name, _)| held(&|facts| facts.formats.contains(name)))
                    .map(|(name, label)| (Choice::Named(name), label)),
            )
            .collect();
        let layouts: Vec<(Choice, &'static str)> = any
            .chain(
                LAYOUTS
                    .into_iter()
                    .filter(|(count, _)| held(&|facts| facts.channels.contains(count)))
                    .map(|(count, label)| (Choice::Count(count), label)),
            )
            .collect();
        let width = |choices: usize| size::FILTER_SEGMENT * choices as f32;
        // A filter with one thing to choose narrows nothing, and is left out.
        let filters = [
            (resolutions.len() > 2).then(|| {
                group(
                    "Resolution",
                    width(resolutions.len()),
                    ui::segmented(
                        "reencode-filter-resolution",
                        &resolutions,
                        filter.resolution.map_or(Choice::Any, Choice::Named),
                        narrow(|filter, choice| filter.resolution = choice.name()),
                        cx,
                    ),
                )
            }),
            (formats.len() > 2).then(|| {
                group(
                    "Audio Format",
                    width(formats.len()),
                    ui::segmented(
                        "reencode-filter-audio",
                        &formats,
                        filter.format.map_or(Choice::Any, Choice::Named),
                        narrow(|filter, choice| filter.format = choice.name()),
                        cx,
                    ),
                )
            }),
            (layouts.len() > 2).then(|| {
                group(
                    "Channels",
                    width(layouts.len()),
                    ui::segmented(
                        "reencode-filter-channels",
                        &layouts,
                        filter.channels.map_or(Choice::Any, Choice::Count),
                        narrow(|filter, choice| filter.channels = choice.count()),
                        cx,
                    ),
                )
            }),
        ];

        let show = ui::segmented(
            "reencode-show",
            &[(Show::All, "All"), (Show::Worth, "Worth Doing")],
            self.show,
            move |show, _, cx| {
                this.update(cx, |this, cx| this.set_show(show, cx)).ok();
            },
            cx,
        );
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_end()
            .gap_x(size::GAP_GROUP)
            .gap_y(size::GAP)
            .px(size::SHEET_PADDING)
            .pb(size::PANE_PADDING)
            .child(group("Resize to", size::MODE_SWITCH_SMALL, resolution))
            .child(group("Encoder", size::MODE_SWITCH_SMALL, encoder))
            .child(group("Quality", size::MODE_SWITCH, quality))
            .child(group("Audio", size::MODE_SWITCH_WIDE, audio))
            .children(filters.into_iter().flatten())
            .child(div().flex_1())
            .child(group("Show", size::MODE_SWITCH_SMALL, show))
    }

    /// The table's titles. Each sorts by its column, and again to reverse.
    fn render_header(&self, widths: [Pixels; 9], cx: &mut Context<Self>) -> Div {
        let t = Theme::of(cx).clone();
        let (sort, ascending) = self.sort;
        let weak = cx.entity().downgrade();
        let choose = ui::Checkbox::new("choose-all", self.all_chosen())
            .accessible_label("Re-encode every video listed")
            .disabled(self.applying() || !self.order.iter().any(|f| self.choosable(*f)))
            .on_toggle(move |_, _, cx| {
                weak.update(cx, |this, cx| this.choose_all(cx)).ok();
            });
        let titles = COLUMNS.iter().zip(widths).map(|(column, width)| {
            let by = *column;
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
        div()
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
            )
            .children(titles)
    }

    /// What the last column says of file `f`: where it stands in the job,
    /// how its re-encode ended, why it is left out, or about how long its
    /// encode would take.
    fn render_state(&self, f: usize, cx: &App) -> Stateful<Div> {
        let t = Theme::of(cx);
        let file = &self.files[f];
        let cell = div().id(("state", f)).min_w_0().truncate();
        match &file.state {
            FileState::Queued => cell.text_color(t.secondary_label).child("Waiting"),
            FileState::Encoding(percent) => cell
                .text_color(t.secondary_label)
                .child(format!("Encoding… {percent}%")),
            FileState::Reading => cell.text_color(t.secondary_label).child("Reading…"),
            FileState::Saved { bytes, took } => {
                let saved = format::size(*bytes);
                match took {
                    Some(took) => {
                        let took = format::took(took.as_secs());
                        cell.text_color(t.green)
                            .child(took.clone())
                            .tip(format!("Re-encoded in {took}, saving {saved}."), None)
                    }
                    None => cell.text_color(t.green).child("Done"),
                }
            }
            FileState::NotSmaller => cell.text_color(t.secondary_label).child("Not smaller").tip(
                "The new file would not have been smaller, so this one was left as it was.",
                None,
            ),
            FileState::Elsewhere => cell
                .text_color(t.secondary_label)
                .child("Being rewritten")
                .tip(
                    "Another job is rewriting this file. It’s read again when that is done.",
                    None,
                ),
            FileState::Failed(message) => {
                // A file kept for later says what it waits for; one that
                // failed says so, with why behind it.
                let held =
                    message.starts_with("Waiting for") || message.starts_with("Not enough room");
                match held {
                    true => cell
                        .text_color(t.orange)
                        .child(message.clone())
                        .tip(message.clone(), None),
                    false => cell
                        .text_color(t.red)
                        .child("Not changed")
                        .tip(message.clone(), None),
                }
            }
            FileState::Unreadable => cell.text_color(t.orange).child("Couldn’t be read").tip(
                "Seer couldn’t read this file, so nothing is known of it.",
                None,
            ),
            FileState::Waiting => {
                let Some(plan) = file.plan else { return cell };
                let chosen = self.chosen(f);
                match (plan.skip, plan.estimate) {
                    (Some(skip), _) if !chosen => cell
                        .text_color(t.secondary_label)
                        .child(skip.label())
                        .tip(skip_reason(skip), None),
                    (_, Some(estimate)) => cell
                        .when(!chosen, |this| this.text_color(t.secondary_label))
                        .child(format::about(self.seconds(estimate)))
                        .when(self.speed != 1., |this| {
                            this.tip("Going by how long recent encodes took.", None)
                        }),
                    (_, None) => cell,
                }
            }
        }
    }

    /// A video's row.
    fn render_file(&self, f: usize, widths: [Pixels; 9], cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::of(cx).clone();
        let file = &self.files[f];
        let readable = file.info.is_some();
        let chosen = self.chosen(f);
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
        // Text that may not fit says the whole of itself on hover.
        let words = |id: &'static str, value: &SharedString, ink: Hsla| {
            div()
                .id((id, f))
                .min_w_0()
                .truncate()
                .text_color(ink)
                .child(value.clone())
                .when(!value.is_empty(), |this| this.tip(value.clone(), None))
                .into_any_element()
        };
        // How many of its lossless tracks the rules would shrink.
        let shrunk = match file.open() {
            true => file.plan.map_or(0, |plan| plan.tracks),
            false => 0,
        };
        let weak = cx.entity().downgrade();
        let choose = self.choosable(f).then(|| {
            ui::Checkbox::new(("choose", f), chosen)
                .accessible_label(format!("Re-encode {}", file.title))
                .disabled(self.applying())
                .on_toggle(move |on, window, cx| {
                    let run = window.modifiers().shift;
                    weak.update(cx, |this, cx| this.choose(f, on, run, cx)).ok();
                })
        });
        let measured = |value: String| div().child(value).into_any_element();
        // The size it would come to, then the share of itself it would
        // lose; what it has come to, once it has been done.
        let after = match (&file.state, file.plan.and_then(|plan| plan.estimate)) {
            (FileState::Saved { bytes, .. }, _) => div()
                .id(("after", f))
                .min_w_0()
                .truncate()
                .text_color(t.green)
                .child(format!("Saved {}", format::size(*bytes)))
                .into_any_element(),
            (_, None) => div().into_any_element(),
            (_, Some(estimate)) => {
                let ink = if chosen { t.label } else { t.secondary_label };
                let share = match file.size {
                    0 => 0,
                    size => (estimate.saved * 100 / size) as u8,
                };
                div()
                    .id(("after", f))
                    .flex()
                    .items_center()
                    .gap(size::GAP)
                    .min_w_0()
                    .text_color(ink)
                    .child(div().flex_none().child(format::size(estimate.bytes)))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(t.secondary_label)
                            .child(format!("−{share}%")),
                    )
                    .tip(
                        format!(
                            "About {}, saving about {}. An estimate.",
                            format::size(estimate.bytes),
                            format::size(estimate.saved)
                        ),
                        None,
                    )
                    .into_any_element()
            }
        };
        let year = file.year.map(|year| year.to_string()).unwrap_or_default();
        div()
            .id(("video", f))
            .flex()
            .items_center()
            .w_full()
            .h(size::ROW)
            .px(size::SHEET_PADDING)
            .font_features(theme::tabular())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(size::CHECKBOX)
                    .mr(size::GAP)
                    .children(choose),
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
                Column::Resolution,
                div()
                    .child(file.facts.resolution.clone())
                    .into_any_element(),
            ))
            .child(cell(
                Column::Video,
                words("picture", &file.facts.video, t.secondary_label),
            ))
            .child(cell(
                Column::BitRate,
                measured(match readable {
                    true => format::bitrate(file.facts.bit_rate),
                    false => String::new(),
                }),
            ))
            .child(cell(
                Column::Audio,
                div()
                    .id(("audio", f))
                    .min_w_0()
                    .truncate()
                    .text_color(t.secondary_label)
                    .child(file.facts.audio.clone())
                    .when(!file.facts.audio.is_empty(), |this| {
                        this.tip(audio_tip(&file.facts.audio, shrunk), None)
                    })
                    .into_any_element(),
            ))
            .child(cell(Column::Size, measured(format::size(file.size))))
            .child(cell(Column::After, after))
            .child(cell(
                Column::Status,
                self.render_state(f, cx)
                    .text_size(text::SMALL)
                    .into_any_element(),
            ))
            .into_any_element()
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if let Some(run) = &self.run {
            let widths = job_widths(job_room(window));
            let items = run.progress.items(range.start, range.len());
            let paused = self.paused(cx);
            return range
                .zip(items)
                .map(|(r, item)| match self.rows[r] {
                    Row::Job(at) => self.render_item(at, &item, paused, widths, cx),
                    _ => div().into_any_element(),
                })
                .collect();
        }
        let widths = column_widths(table_room(window));
        range
            .map(|r| match self.rows[r] {
                Row::File(f) => self.render_file(f, widths, cx),
                Row::Unread(u) => self.render_unread(u, cx),
                Row::Job(_) => div().into_any_element(),
            })
            .collect()
    }

    /// Whether the job the sheet shows is held where it is.
    fn paused(&self, cx: &App) -> bool {
        let Some(run) = self.run.as_ref().filter(|run| run.running) else {
            return false;
        };
        Jobs::global(cx)
            .read(cx)
            .reencoding()
            .is_some_and(|job| job.id == run.id && job.paused())
    }

    /// The job's table titles. None sorts: the files are in the order they
    /// are done.
    fn render_job_header(&self, widths: [Pixels; 5], cx: &App) -> Div {
        let t = Theme::of(cx);
        let titles = JOB_COLUMNS.iter().zip(widths).map(|(column, width)| {
            div()
                .flex()
                .flex_none()
                .w(width)
                .ml(column.gap())
                .min_w_0()
                .when(column.numeric(), |this| this.justify_end())
                .child(div().truncate().child(column.title()))
        });
        div()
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
            .text_color(t.secondary_label)
            .children(titles)
    }

    /// One file of the job: what it is, what it would come to or came to,
    /// and its own progress.
    fn render_item(
        &self,
        at: usize,
        item: &ItemStatus,
        paused: bool,
        widths: [Pixels; 5],
        cx: &App,
    ) -> AnyElement {
        let t = Theme::of(cx);
        let Some(run) = &self.run else {
            return div().into_any_element();
        };
        let file = run.items[at].map(|f| &self.files[f]);
        let path = &run.paths[at];
        let title: SharedString = match file {
            Some(file) => file.title.clone(),
            None => seer_core::cleanup::film(path).title.into(),
        };
        let place: SharedString = match file {
            Some(file) => file.place.clone(),
            None => path.display().to_string().into(),
        };
        let cell = |column: JobColumn, content: AnyElement| {
            let width = widths[JOB_COLUMNS.iter().position(|c| *c == column).unwrap_or(0)];
            div()
                .flex()
                .flex_none()
                .items_center()
                .w(width)
                .ml(column.gap())
                .min_w_0()
                .when(column.numeric(), |this| this.justify_end())
                .child(content)
        };
        let original = match item.bytes_total {
            0 => file.map_or(0, |file| file.size),
            bytes => bytes,
        };
        let after = match (&item.stage, item.bytes_after) {
            (Stage::Done, Some(bytes)) => {
                let saved = original.saturating_sub(bytes);
                div()
                    .id(("job-after", at))
                    .min_w_0()
                    .truncate()
                    .text_color(t.green)
                    .child(format!("Saved {}", format::size(saved)))
                    .tip(format!("Now {}.", format::size(bytes)), None)
                    .into_any_element()
            }
            _ => match file.and_then(|file| file.plan?.estimate) {
                Some(estimate) => div()
                    .id(("job-after", at))
                    .min_w_0()
                    .truncate()
                    .text_color(t.secondary_label)
                    .child(format!("About {}", format::size(estimate.bytes)))
                    .tip(
                        format!(
                            "About {}, saving about {}. An estimate.",
                            format::size(estimate.bytes),
                            format::size(estimate.saved)
                        ),
                        None,
                    )
                    .into_any_element(),
                None => div().into_any_element(),
            },
        };
        let active = item.stage == Stage::Active && run.running;
        div()
            .id(("job-item", at))
            .flex()
            .items_center()
            .w_full()
            .h(size::ROW)
            .px(size::SHEET_PADDING)
            .font_features(theme::tabular())
            .child(cell(
                JobColumn::Name,
                div()
                    .id(("job-name", at))
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .when(!active && item.stage == Stage::Waiting, |this| {
                        this.text_color(t.secondary_label)
                    })
                    .child(title)
                    .tip(place, None)
                    .into_any_element(),
            ))
            .child(cell(
                JobColumn::Resolution,
                div()
                    .text_color(t.secondary_label)
                    .children(file.map(|file| file.facts.resolution.clone()))
                    .into_any_element(),
            ))
            .child(cell(
                JobColumn::Size,
                div().child(format::size(original)).into_any_element(),
            ))
            .child(cell(JobColumn::After, after))
            .child(cell(
                JobColumn::Progress,
                self.render_item_progress(at, item, active, paused, cx)
                    .into_any_element(),
            ))
            .into_any_element()
    }

    /// A file's bar while it is being encoded, and beside it where it
    /// stands: waiting, how far, or how it ended.
    fn render_item_progress(
        &self,
        at: usize,
        item: &ItemStatus,
        active: bool,
        paused: bool,
        cx: &App,
    ) -> Div {
        let t = Theme::of(cx);
        let running = self.run.as_ref().is_some_and(|run| run.running);
        let fraction = match item.bytes_total {
            0 => 0.,
            total => item.bytes_done.min(total) as f32 / total as f32,
        };
        let label = div()
            .id(("job-state", at))
            .flex_none()
            .w(size::REENCODE_STATUS)
            .min_w_0()
            .truncate()
            .text_size(text::SMALL);
        let label = match &item.stage {
            Stage::Active if running => {
                let percent = format::percent(fraction);
                label.text_color(t.secondary_label).child(match paused {
                    true => format!("Paused at {percent}"),
                    false => percent,
                })
            }
            Stage::Waiting if running => label.text_color(t.secondary_label).child("Waiting"),
            Stage::Waiting | Stage::Active => {
                label.text_color(t.secondary_label).child("Not done").tip(
                    "The re-encode stopped before this file, so it is as it was.",
                    None,
                )
            }
            Stage::Done => {
                let done = match item.took {
                    Some(took) => format!("Done in {}", format::took(took.as_secs())),
                    None => "Done".to_owned(),
                };
                label.text_color(t.green).child(done)
            }
            Stage::Skipped => label
                .text_color(t.secondary_label)
                .child("Not smaller")
                .tip(
                    "The new file would not have been smaller, so this one was left as it was.",
                    None,
                ),
            Stage::Failed(message) => {
                let message: SharedString = message.clone().into();
                let held =
                    message.starts_with("Waiting for") || message.starts_with("Not enough room");
                match held {
                    true => label
                        .text_color(t.orange)
                        .child(message.clone())
                        .tip(message, None),
                    false => label
                        .text_color(t.red)
                        .child("Not changed")
                        .tip(message, None),
                }
            }
        };
        div()
            .flex()
            .items_center()
            .gap(size::GAP_GROUP)
            .w_full()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(active, |this| this.child(ui::progress_bar(fraction, cx))),
            )
            .child(label)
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
                    .w(size::CHECKBOX)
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
/// its margins and the tick that leads each row.
fn table_room(window: &Window) -> Pixels {
    let sheet = size::SHEET_FILL_MAX.min(window.viewport_size().width - size::SHEET_GUTTER * 2.);
    sheet - size::HAIRLINE * 2. - size::SHEET_PADDING * 2. - size::CHECKBOX - size::GAP
}

/// The room the job's columns share in the sheet: the sheet's width less
/// its margins. Its rows have no tick.
fn job_room(window: &Window) -> Pixels {
    let sheet = size::SHEET_FILL_MAX.min(window.viewport_size().width - size::SHEET_GUTTER * 2.);
    sheet - size::HAIRLINE * 2. - size::SHEET_PADDING * 2.
}

/// How a re-encode that has ended went, for the footer: "Re-encoded 12
/// videos, saving 120.00 GB. 3 left to do. The originals are in the Trash;
/// the space comes back when it is emptied."
fn job_receipt(items: &[ItemStatus], trash: &str) -> String {
    let (mut done, mut saved, mut left, mut failed) = (0, 0, 0, 0);
    for item in items {
        match &item.stage {
            Stage::Done => {
                done += 1;
                saved += item
                    .bytes_after
                    .map_or(0, |after| item.bytes_total.saturating_sub(after));
            }
            Stage::Waiting | Stage::Active => left += 1,
            Stage::Failed(_) => failed += 1,
            Stage::Skipped => {}
        }
    }
    let mut note = match done {
        0 => "Nothing was re-encoded.".to_owned(),
        n => format!("Re-encoded {}, saving {}.", videos(n), format::size(saved)),
    };
    if left > 0 {
        note = format!("{note} {left} left to do.");
    }
    if failed > 0 {
        note = format!("{note} {failed} not changed.");
    }
    if done > 0 {
        note = format!(
            "{note} The originals are in the {trash}; the space comes back when it is emptied."
        );
    }
    note
}

/// A video's audio in full, and what a re-encode would do to it: "5.1
/// DTS-HD MA · Stereo AC-3. The lossless track becomes E-AC-3."
fn audio_tip(audio: &str, shrunk: u32) -> String {
    match shrunk {
        0 => audio.to_owned(),
        1 => format!("{audio}. The lossless track becomes E-AC-3."),
        n => format!("{audio}. {n} lossless tracks become E-AC-3."),
    }
}

/// Why a video starts unticked, in a sentence, for its tooltip.
fn skip_reason(skip: Skip) -> &'static str {
    match skip {
        Skip::NoVideo => "There is no picture in this file to re-encode.",
        Skip::DolbyVision => {
            "Seer doesn’t re-encode Dolby Vision. The new file would lose the Dolby Vision metadata, with the scene-by-scene tuning it gives a Dolby Vision screen, so the file is left as it is."
        }
        Skip::DolbyVisionLost => {
            "This file says it is Dolby Vision, but the metadata its colours depend on is missing, so a re-encode can’t put them right. It is left as it is."
        }
        Skip::Unknown => {
            "Its bit rate isn’t known, so there is no telling what a re-encode would save. Tick it to try."
        }
        Skip::AlreadySmall => {
            "A re-encode would save less than a quarter of it, at some cost in quality. Tick it to re-encode it anyway."
        }
    }
}

/// What Re-encode will do, for the footer: "Saves about 210.00 GB · about 18
/// hours." Both are estimates and are said to be.
fn plan_note(totals: Totals) -> String {
    let known = totals.files - totals.unknown;
    let mut note = match known {
        0 => "No estimate for these.".to_owned(),
        _ => format!(
            "Saves about {} · {}.",
            format::size(totals.saved),
            format::about(totals.seconds)
        ),
    };
    if totals.unknown > 0 && known > 0 {
        note = format!("{note} {} more with no estimate.", totals.unknown);
    }
    if totals.beside > 0 {
        let which = match (totals.beside, totals.files) {
            (1, 1) => "It is".to_owned(),
            (all, files) if all == files => "They are".to_owned(),
            (1, _) => "1 is".to_owned(),
            (n, _) => format!("{n} are"),
        };
        note = format!(
            "{note} {which} encoded beside the original: the startup disk hasn’t the room."
        );
    }
    note
}

fn videos(n: usize) -> String {
    format::count(n, "video")
}

impl Render for Reencode {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::of(cx).clone();
        let this = cx.entity().downgrade();
        let (dismiss, confirm) = (this.clone(), this.clone());
        // A control that had the keyboard may have scrolled out of the
        // table: the sheet takes the keyboard back, so its keys still work.
        if !self.focus.contains_focused(window, cx) {
            let focus = self.focus.clone();
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        }

        let mut sheet = ui::Sheet::new(
            "re-encode",
            platform::label(Command::Reencode).trim_end_matches('…'),
        )
        .status(self.status())
        .focus(&self.focus)
        .on_dismiss(move |_, cx| {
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
            return match self.scanning {
                true => sheet.note(ui::progress_bar(fraction, cx)).button(close(
                    "cancel-reencode",
                    "Cancel",
                    cx,
                )),
                false => sheet.button(close("close-reencode", "Done", cx).primary()),
            }
            .into_any_element();
        }

        let widths = column_widths(table_room(window));
        let in_job = self.run.is_some();
        let table = match self.rows.is_empty() {
            true => div()
                .flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(t.secondary_label)
                .child(match (self.scanning, self.filter == Filter::default()) {
                    (true, _) => "Nothing to list yet.",
                    (false, true) => {
                        "Nothing here is worth re-encoding with these rules. Show All lists every video."
                    }
                    (false, false) => "No video matches these filters.",
                })
                .into_any_element(),
            false => uniform_list(
                "reencode-rows",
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
                // A job shows only its own files: the rules and filters
                // that chose them have no say in it.
                .when(!in_job, |this| this.child(self.render_options(cx)))
                .child(match in_job {
                    true => self.render_job_header(job_widths(job_room(window)), cx),
                    false => self.render_header(widths, cx),
                })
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
            0 => "Re-encode".to_owned(),
            n => format!("Re-encode {}", format::count(n, "Video")),
        };
        let running = self.run.as_ref().filter(|run| run.running);
        let sheet = if let Some(run) = running {
            // While it runs: which file it is on and about how long is
            // left, and the ways to hold, stop or leave it.
            let detail = run.progress.detail();
            let stopping = run.progress.cancelled();
            let total = detail.items;
            let at = detail.active.unwrap_or(detail.files_done as usize) + 1;
            let (paused, finishing, left) = {
                let jobs = Jobs::global(cx);
                let jobs = jobs.read(cx);
                let job = jobs.reencoding().filter(|job| job.id == run.id);
                (
                    job.is_some_and(|job| job.paused()),
                    job.is_some_and(|job| job.finishing()),
                    job.and_then(|job| job.time_left()),
                )
            };
            let left = left
                .map(|left| format!(" · {} left", format::about(left.as_secs())))
                .unwrap_or_default();
            let fraction = run.progress.fraction();
            let done = format::percent(fraction);
            let note = match (stopping, paused, finishing) {
                (true, _, _) => "Stopping… The file in hand is left as it was.".to_owned(),
                (false, true, _) => format!(
                    "Paused at file {} of {total} · {done}. The computer may sleep.",
                    at.min(total)
                ),
                (false, false, true) => format!(
                    "Encoding file {} of {total} · {done}. It stops once this file is done.",
                    at.min(total)
                ),
                (false, false, false) => format!(
                    "Encoding file {} of {total} · {done}{left}. It carries on if you close this.",
                    at.min(total)
                ),
            };
            // The whole job's bar over what it is doing and how long is
            // left, which follows how long the files done really took.
            sheet
                .note(
                    div()
                        .flex()
                        .flex_col()
                        .gap(size::GAP_SMALL)
                        .font_features(theme::tabular())
                        .child(ui::progress_bar(fraction, cx))
                        .child(div().truncate().child(note)),
                )
                .button(
                    ui::Button::new("pause-reencode", if paused { "Resume" } else { "Pause" })
                        .disabled(stopping)
                        .on_click(cx.listener(move |this, _, _, cx| this.pause(!paused, cx))),
                )
                .button(
                    ui::Button::new(
                        "finish-reencode",
                        if finishing {
                            "Carry On After This File"
                        } else {
                            "Stop After This File"
                        },
                    )
                    .disabled(stopping)
                    .on_click(cx.listener(move |this, _, _, cx| this.finish(!finishing, cx))),
                )
                .button(
                    ui::Button::new("stop-reencode", JobKind::Reencode.stop_label())
                        .disabled(stopping)
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
                .button(
                    ui::Button::new("background-reencode", "Run in Background")
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                )
        } else if let Some(run) = &self.run {
            // Ended: how it went, and the way back to the folder's videos.
            let items = run.progress.items(0, run.items.len());
            sheet
                .note(job_receipt(&items, platform::trash()))
                .button(
                    ui::Button::new("leave-job", "Show All Videos")
                        .on_click(cx.listener(|this, _, _, cx| this.leave_job(cx))),
                )
                .button(close("close-reencode", "Done", cx).primary())
        } else if self.scanning || self.asked {
            sheet
                .note(match self.asked {
                    true => div().child("Starting…").into_any_element(),
                    false => ui::progress_bar(fraction, cx).into_any_element(),
                })
                .button(close("cancel-reencode", "Cancel", cx))
                .button(
                    ui::Button::new("apply-reencode", label)
                        .primary()
                        .disabled(true),
                )
        } else if totals.files == 0 {
            let (done, saved) =
                self.files
                    .iter()
                    .fold((0, 0), |(done, saved), file| match file.state {
                        FileState::Saved { bytes, .. } => (done + 1, saved + bytes),
                        _ => (done, saved),
                    });
            let trash = platform::trash();
            let note = match done {
                0 => "No video is ticked. Tick the ones to re-encode.".to_owned(),
                n => format!(
                    "Re-encoded {}, saving {}. The originals are in the {trash}; the space comes back when it is emptied.",
                    videos(n),
                    format::size(saved)
                ),
            };
            sheet
                .note(note)
                .button(close("close-reencode", "Done", cx).primary())
        } else {
            let trash = platform::trash();
            let originals = match totals.files {
                1 => format!("The original goes to the {trash}."),
                _ => format!("Originals go to the {trash}."),
            };
            let busy = !Jobs::global(cx).read(cx).can_reencode();
            sheet
                .note(match busy {
                    true => "A re-encode is already running. These can be started when it ends."
                        .to_owned(),
                    false => format!("{} {originals}", plan_note(totals)),
                })
                .button(close("close-reencode", "Cancel", cx))
                .button(
                    ui::Button::new("apply-reencode", label)
                        .primary()
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                )
        };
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
        COLUMNS, Column, Facts, Filter, JOB_COLUMNS, SortFacts, Totals, audio_tip, column_widths,
        compare, job_receipt, job_widths, known_format, plan_note, reaches,
    };
    use gpui_kit::px;
    use seer_core::job::{ItemStatus, Stage};
    use seer_core::reencode::Sound;
    use std::cmp::Ordering as Order;
    use std::path::{Path, PathBuf};

    fn facts<'a>(title: &'a str) -> SortFacts<'a> {
        SortFacts {
            title,
            place: title,
            year: None,
            readable: true,
            pixels: 0,
            video: "",
            bit_rate: 0,
            sound: Sound::default(),
            size: 0,
            saved: None,
            seconds: None,
        }
    }

    #[test]
    fn videos_sort_by_resolution_audio_and_saving() {
        let uhd = SortFacts {
            pixels: 3840 * 2160,
            saved: Some(17),
            sound: Sound {
                lossless: true,
                channels: 8,
                bit_rate: 4_000_000,
            },
            ..facts("B")
        };
        let hd = SortFacts {
            pixels: 1920 * 1080,
            sound: Sound {
                lossless: false,
                channels: 6,
                bit_rate: 640_000,
            },
            ..facts("A")
        };
        // Largest first is what a first click gives.
        assert_eq!(compare(&uhd, &hd, Column::Resolution, false), Order::Less);
        assert_eq!(compare(&uhd, &hd, Column::Audio, false), Order::Less);
        assert_eq!(compare(&uhd, &hd, Column::Name, true), Order::Greater);
        // A video with no estimate comes after one with, either way round.
        assert_eq!(compare(&uhd, &hd, Column::After, false), Order::Less);
        assert_eq!(compare(&uhd, &hd, Column::After, true), Order::Less);
        // An unreadable file comes last whatever the sort.
        let unread = SortFacts {
            readable: false,
            ..facts("0")
        };
        assert_eq!(compare(&unread, &hd, Column::Name, true), Order::Greater);
        assert_eq!(compare(&unread, &hd, Column::Name, false), Order::Greater);
    }

    #[test]
    fn filters_narrow_by_resolution_format_and_channels() {
        let film = Facts {
            resolution: "4K".into(),
            formats: vec!["dts-hd", "ac3"],
            channels: vec![8, 6],
            ..Facts::default()
        };
        assert!(Filter::default().admits(&film));
        let narrowed = |resolution, format, channels| Filter {
            resolution,
            format,
            channels,
        };
        assert!(narrowed(Some("4K"), Some("dts-hd"), Some(8)).admits(&film));
        assert!(narrowed(None, Some("ac3"), Some(6)).admits(&film));
        assert!(!narrowed(Some("1080p"), None, None).admits(&film));
        assert!(!narrowed(None, Some("flac"), None).admits(&film));
        assert!(!narrowed(None, None, Some(2)).admits(&film));
        assert_eq!(known_format("dts-hd"), Some("dts-hd"));
        assert_eq!(known_format("wmav2"), None);
    }

    #[test]
    fn the_footer_says_what_is_estimated_and_where_it_is_encoded() {
        let totals = Totals {
            files: 15,
            saved: 210_000_000_000,
            seconds: 18 * 3600,
            unknown: 0,
            beside: 0,
        };
        assert_eq!(plan_note(totals), "Saves about 210.00 GB · about 18 hours.");
        let some_unknown = Totals {
            unknown: 2,
            ..totals
        };
        assert!(plan_note(some_unknown).ends_with("2 more with no estimate."));
        let none_known = Totals {
            files: 2,
            unknown: 2,
            ..Totals::default()
        };
        assert_eq!(plan_note(none_known), "No estimate for these.");
        assert_eq!(audio_tip("5.1 AC-3", 0), "5.1 AC-3");
        assert_eq!(
            audio_tip("5.1 TrueHD", 1),
            "5.1 TrueHD. The lossless track becomes E-AC-3."
        );
        let beside = Totals {
            beside: 1,
            ..totals
        };
        assert!(plan_note(beside).contains("1 is encoded beside the original"));
    }

    #[test]
    fn columns_share_the_room_and_keep_the_name_readable() {
        let widths = column_widths(px(1100.));
        let gaps = COLUMNS
            .iter()
            .fold(px(0.), |sum, column| sum + column.gap());
        let total = widths.iter().fold(px(0.), |sum, width| sum + *width) + gaps;
        assert!(total <= px(1100.), "{total:?}");
        assert!(widths[0] > widths[3], "the name gets the most");
        // Too narrow for everything: the name keeps its floor.
        let narrow = column_widths(px(300.));
        assert!(narrow[0] >= super::size::CLEANUP_NAME_MIN);
    }

    #[test]
    fn the_job_table_fits_its_room() {
        let widths = job_widths(px(1100.));
        let gaps = JOB_COLUMNS
            .iter()
            .fold(px(0.), |sum, column| sum + column.gap());
        let total = widths.iter().fold(px(0.), |sum, width| sum + *width) + gaps;
        assert!(total <= px(1100.), "{total:?}");
        assert!(job_widths(px(300.))[0] >= super::size::CLEANUP_NAME_MIN);
    }

    #[test]
    fn a_job_that_ended_says_what_it_saved_and_what_it_left() {
        let item = |stage: Stage, after: Option<u64>| ItemStatus {
            name: String::new(),
            bytes_done: 0,
            bytes_total: 10_000_000_000,
            files: 1,
            stage,
            expected: None,
            took: None,
            bytes_after: after,
            moved_to: None,
        };
        let items = [
            item(Stage::Done, Some(3_000_000_000)),
            item(Stage::Done, Some(4_000_000_000)),
            item(Stage::Waiting, None),
            item(Stage::Failed("broken".into()), None),
            item(Stage::Skipped, None),
        ];
        assert_eq!(
            job_receipt(&items, "Trash"),
            "Re-encoded 2 videos, saving 13.00 GB. 1 left to do. 1 not changed. \
             The originals are in the Trash; the space comes back when it is emptied."
        );
        assert_eq!(
            job_receipt(&[item(Stage::Waiting, None)], "Trash"),
            "Nothing was re-encoded. 1 left to do."
        );
    }

    #[test]
    fn a_sheet_shows_only_a_reencode_with_videos_under_its_folder() {
        let job: Vec<PathBuf> = ["/Series/Show/S01/a.mkv", "/Series/Show/S02/b.mkv"]
            .iter()
            .map(PathBuf::from)
            .collect();
        assert!(reaches(Path::new("/Series/Show"), &job));
        assert!(reaches(Path::new("/Series"), &job));
        assert!(reaches(Path::new("/Series/Show/S02"), &job));
        assert!(!reaches(Path::new("/Series/Doctor Who"), &job));
        // A folder whose name only begins the same is another folder.
        assert!(!reaches(Path::new("/Series/Sho"), &job));
        assert!(!reaches(Path::new("/Series/Show"), &[]));
    }
}
