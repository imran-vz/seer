//! Long work the app runs in the background (copies, moves, rewrites of
//! files) and how it reports itself: a list of the items asked for, each
//! with its stage and its bytes, and one way to stop it all.
//!
//! The work fills in a [`Progress`] as it goes, from whatever thread it runs
//! on; the app reads it to draw progress, and sets its stop flag. When the
//! work ends it says how it went in an [`Outcome`].
//!
//! Work run by another process (a re-encode, `crate::worker`) is shown
//! through a [`Snapshot`] of its `Progress`, written down by the process
//! doing the work and put into a `Progress` of the app's own.

use crate::mtp::{lock, name_of};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Shared with the UI: how far a job is, and the way to stop it.
#[derive(Default)]
pub struct Progress {
    bytes_done: AtomicU64,
    bytes_total: AtomicU64,
    files_done: AtomicU64,
    files_total: AtomicU64,
    cancel: AtomicBool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// One per item that was asked for, in the order given.
    items: Vec<ItemStatus>,
    active: Option<usize>,
    /// The file in hand, which is inside the active item when that is a folder.
    /// When several are in hand, the one begun last.
    file: String,
}

/// How far one of the items asked for has got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    Waiting,
    Active,
    Done,
    /// Nothing to do: it is already where it was being moved to.
    Skipped,
    Failed(String),
}

/// One of the items asked for: a file, or a folder with all that is in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemStatus {
    pub name: String,
    pub bytes_done: u64,
    /// Zero until it has been sized, and for items that move without their
    /// data being read (a rename, or a device moving its own file).
    pub bytes_total: u64,
    /// Files in it; one for a file.
    pub files: u64,
    pub stage: Stage,
    /// About how long its work should take, where the work can say.
    pub expected: Option<Duration>,
    /// Once done, how long its work took, where the work measures it.
    pub took: Option<Duration>,
    /// Once done, its size afterwards, where the work changes it (a
    /// re-encode).
    pub bytes_after: Option<u64>,
    /// Where it is now, when it was renamed or moved after it was listed
    /// and the work followed it there (a re-encode).
    #[serde(default)]
    pub moved_to: Option<PathBuf>,
}

/// Where a job is right now, for showing to the user.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Detail {
    /// The file in hand. Empty before the first one starts.
    pub name: String,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// How many items were asked for, and which of them is in hand.
    pub items: usize,
    pub active: Option<usize>,
}

impl Progress {
    /// By bytes where data is read, otherwise by files. Zero until the
    /// items have been sized.
    pub fn fraction(&self) -> f32 {
        let part = |done: &AtomicU64, total: u64| {
            (done.load(Ordering::Relaxed) as f64 / total as f64).min(1.) as f32
        };
        match (
            self.bytes_total.load(Ordering::Relaxed),
            self.files_total.load(Ordering::Relaxed),
        ) {
            (0, 0) => 0.,
            (0, files) => part(&self.files_done, files),
            (bytes, _) => part(&self.bytes_done, bytes),
        }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// The stop flag itself, for work that takes one.
    pub fn stop_flag(&self) -> &AtomicBool {
        &self.cancel
    }

    pub fn detail(&self) -> Detail {
        let state = self.state();
        Detail {
            name: state.file.clone(),
            files_done: self.files_done.load(Ordering::Relaxed),
            files_total: self.files_total.load(Ordering::Relaxed),
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            bytes_total: self.bytes_total.load(Ordering::Relaxed),
            items: state.items.len(),
            active: state.active,
        }
    }

    /// The items asked for, from `start`, at most `count` of them. A window
    /// rather than all, so showing a transfer of thousands stays cheap.
    pub fn items(&self, start: usize, count: usize) -> Vec<ItemStatus> {
        let state = self.state();
        state
            .items
            .iter()
            .skip(start)
            .take(count)
            .cloned()
            .collect()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Starts the list of items, one per path, each waiting.
    pub fn list(&self, sources: &[PathBuf]) {
        self.state().items = sources
            .iter()
            .map(|source| ItemStatus {
                name: name_of(source),
                bytes_done: 0,
                bytes_total: 0,
                files: 0,
                stage: Stage::Waiting,
                expected: None,
                took: None,
                bytes_after: None,
                moved_to: None,
            })
            .collect();
    }

    /// Says that the item at `index` is now at `path`: it was renamed or
    /// moved, and the work followed it.
    pub fn moved(&self, index: usize, path: &Path) {
        let mut state = self.state();
        if state.active == Some(index) {
            state.file = name_of(path);
        }
        if let Some(item) = state.items.get_mut(index) {
            item.name = name_of(path);
            item.moved_to = Some(path.to_owned());
        }
    }

    /// Says how big the item at `index` is, and how many files it holds.
    pub fn size(&self, index: usize, bytes: u64, files: u64) {
        self.bytes_total.fetch_add(bytes, Ordering::Relaxed);
        self.files_total.fetch_add(files, Ordering::Relaxed);
        if let Some(item) = self.state().items.get_mut(index) {
            item.bytes_total = bytes;
            item.files = files;
        }
    }

    /// Moves the item at `index` on. `Active` makes it the one in hand.
    pub fn stage(&self, index: usize, stage: Stage) {
        let mut state = self.state();
        state.active = match stage {
            Stage::Active => Some(index),
            _ => state.active.filter(|active| *active != index),
        };
        if let Some(item) = state.items.get_mut(index) {
            if stage == Stage::Done {
                item.bytes_done = item.bytes_total;
            }
            item.stage = stage;
        }
    }

    /// Says about how long the work on the item at `index` should take.
    pub fn expect(&self, index: usize, expected: Option<Duration>) {
        if let Some(item) = self.state().items.get_mut(index) {
            item.expected = expected;
        }
    }

    /// Says what the item at `index` came to once done: how long its work
    /// took, and its size afterwards, where the work knows them.
    pub fn result(&self, index: usize, took: Option<Duration>, bytes_after: Option<u64>) {
        if let Some(item) = self.state().items.get_mut(index) {
            item.took = took;
            item.bytes_after = bytes_after;
        }
    }

    /// Counts `amount` more bytes done, in the item in hand.
    pub fn add(&self, amount: u64) {
        self.bytes_done.fetch_add(amount, Ordering::Relaxed);
        let mut state = self.state();
        if let Some(active) = state.active
            && let Some(item) = state.items.get_mut(active)
        {
            item.bytes_done = (item.bytes_done + amount).min(item.bytes_total);
        }
    }

    /// Names the file in hand.
    pub fn begin_file(&self, name: &str) {
        self.state().file = name.to_owned();
    }

    /// Counts `count` more files done.
    pub fn end_files(&self, count: u64) {
        self.files_done.fetch_add(count, Ordering::Relaxed);
    }

    /// Everything it says, to be shown by another process. The stop flag
    /// is not part of it.
    pub fn snapshot(&self) -> Snapshot {
        let state = self.state();
        Snapshot {
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            bytes_total: self.bytes_total.load(Ordering::Relaxed),
            files_done: self.files_done.load(Ordering::Relaxed),
            files_total: self.files_total.load(Ordering::Relaxed),
            items: state.items.clone(),
            active: state.active,
            file: state.file.clone(),
        }
    }

    /// Makes it say what `snapshot` says, leaving its stop flag as it is.
    pub fn restore(&self, snapshot: &Snapshot) {
        let mut state = self.state();
        self.bytes_done
            .store(snapshot.bytes_done, Ordering::Relaxed);
        self.bytes_total
            .store(snapshot.bytes_total, Ordering::Relaxed);
        self.files_done
            .store(snapshot.files_done, Ordering::Relaxed);
        self.files_total
            .store(snapshot.files_total, Ordering::Relaxed);
        state.items.clone_from(&snapshot.items);
        state.active = snapshot.active;
        state.file.clone_from(&snapshot.file);
    }
}

/// What a [`Progress`] says at one moment, as it is written down.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub files_done: u64,
    pub files_total: u64,
    pub items: Vec<ItemStatus>,
    pub active: Option<usize>,
    pub file: String,
}

impl Snapshot {
    /// As a run cut off without warning left it: the item that was in
    /// hand is waiting again, since nothing came of it.
    pub fn interrupted(mut self) -> Snapshot {
        if let Some(item) = self.active.and_then(|active| self.items.get_mut(active)) {
            item.stage = Stage::Waiting;
        }
        self.active = None;
        self.file.clear();
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// Items that got done.
    pub done: usize,
    /// Name and reason for each top-level item that did not.
    pub failed: Vec<(String, String)>,
    pub cancelled: bool,
}

impl Outcome {
    /// Records that the item at `index` did not get done, and why.
    pub fn fail(&mut self, progress: &Progress, index: usize, name: String, e: &anyhow::Error) {
        let reason = reason(e);
        progress.stage(index, Stage::Failed(reason.clone()));
        self.failed.push((name, reason));
    }
}

/// Why an item did not get done, in plain words. A file inside a folder is
/// named ahead of the reason.
pub fn reason(error: &anyhow::Error) -> String {
    use std::io::ErrorKind as Kind;
    let mut parts: Vec<String> = error.chain().map(|cause| cause.to_string()).collect();
    if let Some(io) = error.root_cause().downcast_ref::<std::io::Error>() {
        let plain = match io.kind() {
            Kind::NotFound => "It is no longer there. It may have been moved or deleted.",
            Kind::PermissionDenied => {
                "Seer doesn’t have permission. Allow access in System Settings › Privacy & Security › Files and Folders."
            }
            Kind::StorageFull | Kind::QuotaExceeded => "The disk is full.",
            Kind::ReadOnlyFilesystem => "The disk can’t be written to.",
            Kind::FileTooLarge => "The file is too large for that disk’s format.",
            Kind::InvalidFilename => "The disk’s format doesn’t allow that name.",
            Kind::AlreadyExists => "An item with that name is already there.",
            _ => "",
        };
        if !plain.is_empty()
            && let Some(last) = parts.last_mut()
        {
            *last = plain.to_owned();
        }
    }
    parts.join(": ")
}
