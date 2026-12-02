//! Copying and moving files and folders: within the Mac, within a device,
//! and between the two in either direction.
//!
//! Nothing is ever overwritten. An item whose name is taken at the
//! destination arrives as "name 2". A move removes each original only after
//! its copy is complete.
//!
//! On the Mac, a move within one disk is a rename and a copy within one APFS
//! disk is a clone, of a whole folder at once where it can be. Anything else
//! is read and written, several small files at a time, since for them the
//! system calls cost more than the data.

use crate::bitrate::Cancelled;
use crate::mtp::{self, Place, lock};
use anyhow::{Context as _, anyhow, bail};
use bytes::Bytes;
use futures::executor::block_on;
use mtp_rs::mtp::{ByteRange, DEFAULT_CANCEL_TIMEOUT, NewObjectInfo, ObjectHandle, Storage};
use std::collections::HashSet;
use std::io::{Read as _, Write as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::SystemTime;

/// Bytes read from disk per write to a device. Large enough that the USB
/// link, not the reads, sets the pace.
const UPLOAD_CHUNK: usize = 1 << 20;
/// How many files are copied at once on the Mac.
const WORKERS: usize = 6;
/// Files this big or bigger are copied one at a time, so a spinning disk
/// isn't made to seek between them.
const BIG_FILE: u64 = 8 << 20;
/// Bytes per read when copying between disks on the Mac. Large reads matter
/// most for data that is not already in memory.
const COPY_CHUNK: usize = 4 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Copy,
    Move,
}

/// Shared with the UI: how far a transfer is, and the way to stop it.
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    Waiting,
    Active,
    Done,
    /// Nothing to do: it is already where it was being moved to.
    Skipped,
    Failed(String),
}

/// One of the items asked for: a file, or a folder with all that is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemStatus {
    pub name: String,
    pub bytes_done: u64,
    /// Zero until it has been sized, and for items that move without their
    /// data being read (a rename, or a device moving its own file).
    pub bytes_total: u64,
    /// Files in it; one for a file.
    pub files: u64,
    pub stage: Stage,
}

/// Where a transfer is right now, for showing to the user.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Detail {
    /// The file being copied or moved. Empty before the first one starts.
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

    fn list(&self, sources: &[PathBuf]) {
        self.state().items = sources
            .iter()
            .map(|source| ItemStatus {
                name: mtp::name_of(source),
                bytes_done: 0,
                bytes_total: 0,
                files: 0,
                stage: Stage::Waiting,
            })
            .collect();
    }

    fn size(&self, index: usize, bytes: u64, files: u64) {
        self.bytes_total.fetch_add(bytes, Ordering::Relaxed);
        self.files_total.fetch_add(files, Ordering::Relaxed);
        if let Some(item) = self.state().items.get_mut(index) {
            item.bytes_total = bytes;
            item.files = files;
        }
    }

    fn stage(&self, index: usize, stage: Stage) {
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

    fn add(&self, amount: u64) {
        self.bytes_done.fetch_add(amount, Ordering::Relaxed);
        let mut state = self.state();
        if let Some(active) = state.active
            && let Some(item) = state.items.get_mut(active)
        {
            item.bytes_done = (item.bytes_done + amount).min(item.bytes_total);
        }
    }

    fn begin_file(&self, name: &str) {
        self.state().file = name.to_owned();
    }

    fn end_files(&self, count: u64) {
        self.files_done.fetch_add(count, Ordering::Relaxed);
    }
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// Top-level items that arrived.
    pub done: usize,
    /// Name and reason for each top-level item that did not.
    pub failed: Vec<(String, String)>,
    pub cancelled: bool,
}

impl Outcome {
    /// Records that the item at `index` did not arrive, and why.
    fn fail(&mut self, progress: &Progress, index: usize, name: String, e: &anyhow::Error) {
        let reason = reason(e);
        progress.stage(index, Stage::Failed(reason.clone()));
        self.failed.push((name, reason));
    }
}

/// A file or folder to transfer, with everything inside it.
struct Item {
    name: String,
    path: PathBuf,
    /// Set for items on a device.
    handle: Option<ObjectHandle>,
    size: u64,
    modified: Option<SystemTime>,
    /// `Some` for folders.
    children: Option<Vec<Item>>,
    /// True when a folder holds a link. A copy follows links, and a clone of
    /// the whole folder would keep them as links instead.
    linked: bool,
}

impl Item {
    fn bytes(&self) -> u64 {
        match &self.children {
            Some(children) => children.iter().map(Item::bytes).sum(),
            None => self.size,
        }
    }

    fn files(&self) -> u64 {
        match &self.children {
            Some(children) => children.iter().map(Item::files).sum(),
            None => 1,
        }
    }
}

/// A folder to put things in.
#[derive(Clone, Copy)]
enum Target<'a> {
    Local(&'a Path),
    Device(&'a Storage, Option<ObjectHandle>),
}

/// Copies or moves `sources` into the folder `dest`. Blocks until done or
/// cancelled through `progress`.
pub fn run(sources: &[PathBuf], dest: &Path, mode: Mode, progress: &Progress) -> Outcome {
    let mut outcome = Outcome::default();
    progress.list(sources);
    let mut destination = match Destination::open(dest) {
        Ok(destination) => destination,
        Err(e) => {
            for (index, source) in sources.iter().enumerate() {
                outcome.fail(progress, index, mtp::name_of(source), &e);
            }
            return outcome;
        }
    };

    // Sizes first, so the bar is honest from the start. Listings made here
    // are the ones the transfer needs anyway.
    let mut planned = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        if progress.cancelled() {
            outcome.cancelled = true;
            return outcome;
        }
        match Plan::new(source, dest, mode, &destination) {
            Ok(Some(plan)) => {
                progress.size(index, plan.bytes(), plan.files());
                planned.push((index, plan));
            }
            // Already where it is being moved to.
            Ok(None) => progress.stage(index, Stage::Skipped),
            Err(e) => outcome.fail(progress, index, mtp::name_of(source), &e),
        }
    }

    for (index, plan) in planned {
        if progress.cancelled() {
            outcome.cancelled = true;
            break;
        }
        let name = plan.name().to_owned();
        progress.stage(index, Stage::Active);
        match plan.execute(&mut destination, mode, progress) {
            Ok(()) => {
                progress.stage(index, Stage::Done);
                outcome.done += 1;
            }
            Err(e) if e.is::<Cancelled>() => {
                progress.stage(index, Stage::Waiting);
                outcome.cancelled = true;
                break;
            }
            Err(e) => outcome.fail(progress, index, name, &e),
        }
    }
    outcome
}

/// The folder being transferred into, and the names already in it.
struct Destination {
    path: PathBuf,
    device: Option<Place>,
    /// Lowercased; Android's storage ignores case, as most Macs do.
    names: HashSet<String>,
}

impl Destination {
    fn open(path: &Path) -> anyhow::Result<Destination> {
        let (device, names) = if mtp::is_device_path(path) {
            let path = mtp::landing(path)?;
            let place = mtp::place(&path)?;
            let names = place.children()?;
            let names = names.iter().map(|o| o.filename.to_lowercase()).collect();
            (Some(place), names)
        } else {
            let names = std::fs::read_dir(path)
                .with_context(|| format!("“{}” can’t be opened", path.display()))?
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_lowercase())
                .collect();
            (None, names)
        };
        Ok(Destination {
            path: path.to_owned(),
            device,
            names,
        })
    }

    fn target(&self) -> Target<'_> {
        match &self.device {
            Some(place) => Target::Device(&place.storage, place.handle),
            None => Target::Local(&self.path),
        }
    }

    fn has(&self, name: &str) -> bool {
        self.names.contains(&name.to_lowercase())
    }

    /// `name`, or "name 2", "name 3"… if that is taken. Claims the result.
    fn claim(&mut self, name: &str, is_dir: bool) -> String {
        let (stem, extension) = match name.rfind('.').filter(|i| *i > 0 && !is_dir) {
            Some(dot) => name.split_at(dot),
            None => (name, ""),
        };
        let mut candidate = name.to_owned();
        let mut n = 2;
        while self.has(&candidate) {
            candidate = format!("{stem} {n}{extension}");
            n += 1;
        }
        self.names.insert(candidate.to_lowercase());
        candidate
    }
}

/// How one selected item will get to the destination.
enum Plan {
    /// Read from one side and written to the other, item by item.
    Stream { item: Item, source: Option<Place> },
    /// Done by the device itself; no data crosses the cable.
    OnDevice { source: Place },
    /// A rename on the same disk.
    Rename { source: PathBuf },
}

impl Plan {
    fn new(
        source: &Path,
        dest: &Path,
        mode: Mode,
        destination: &Destination,
    ) -> anyhow::Result<Option<Plan>> {
        if mode == Mode::Move && source.parent() == Some(dest) {
            return Ok(None);
        }
        if dest.starts_with(source) {
            bail!("A folder can’t be put inside itself.");
        }
        let on_device = mtp::is_device_path(source);
        Ok(Some(match (on_device, &destination.device) {
            (true, Some(to)) => {
                let from = mtp::place(source)?;
                if from.device != to.device {
                    bail!("Copy it to the Mac first, then to the other device.");
                }
                Plan::OnDevice { source: from }
            }
            (true, None) => {
                let from = mtp::place(source)?;
                let item = device_item(&from)?;
                Plan::Stream {
                    item,
                    source: Some(from),
                }
            }
            // On one disk a move is a rename. Across disks the data has to
            // be read and written, so it is sized and shown like a copy.
            (false, None) if mode == Mode::Move && same_disk(source, dest) => Plan::Rename {
                source: source.to_owned(),
            },
            (false, _) => Plan::Stream {
                item: local_item(source)?,
                source: None,
            },
        }))
    }

    fn name(&self) -> &str {
        match self {
            Plan::Stream { item, .. } => &item.name,
            Plan::OnDevice { source } => source
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default(),
            Plan::Rename { source } => source
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default(),
        }
    }

    /// The bytes that will be read. None where the item moves whole.
    fn bytes(&self) -> u64 {
        match self {
            Plan::Stream { item, .. } => item.bytes(),
            _ => 0,
        }
    }

    fn files(&self) -> u64 {
        match self {
            Plan::Stream { item, .. } => item.files(),
            _ => 1,
        }
    }

    fn execute(
        self,
        destination: &mut Destination,
        mode: Mode,
        progress: &Progress,
    ) -> anyhow::Result<()> {
        match self {
            Plan::Stream { item, source } => {
                let name = destination.claim(&item.name, item.children.is_some());
                let handle = transfer(
                    &item,
                    source.as_ref(),
                    destination.target(),
                    &name,
                    mode,
                    progress,
                )?;
                if let (Some(place), Some(handle)) = (&destination.device, handle) {
                    place.remember(&name, handle);
                }
                if let (Mode::Move, Some(source)) = (mode, &source) {
                    source.forget();
                }
                Ok(())
            }
            Plan::OnDevice { source } => {
                let to = destination.device.as_ref().expect("planned for a device");
                let name = source.name();
                if destination.has(&name) {
                    bail!("An item with that name is already there.");
                }
                let handle = source.handle.context("A storage can’t be copied.")?;
                progress.begin_file(&name);
                let parent = to.handle.unwrap_or(ObjectHandle::ROOT);
                let storage = Some(to.storage.id());
                match mode {
                    Mode::Copy => {
                        block_on(source.storage.copy_object(handle, parent, storage))
                            .map_err(|e| source.fail(e))?;
                    }
                    Mode::Move => {
                        block_on(source.storage.move_object(handle, parent, storage))
                            .map_err(|e| source.fail(e))?;
                        source.forget();
                        to.remember(&name, handle);
                    }
                }
                destination.names.insert(name.to_lowercase());
                progress.end_files(1);
                Ok(())
            }
            Plan::Rename { source } => {
                let is_dir = source.is_dir();
                let name = destination.claim(&mtp::name_of(&source), is_dir);
                let target = destination.path.join(&name);
                progress.begin_file(&name);
                match std::fs::rename(&source, &target) {
                    Ok(()) => {
                        progress.end_files(1);
                        Ok(())
                    }
                    // Another disk after all: copy across, then remove the
                    // original. Each file counts itself as it finishes.
                    Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                        let item = local_item(&source)?;
                        transfer(&item, None, destination.target(), &name, mode, progress)?;
                        Ok(())
                    }
                    Err(e) => Err(e.into()),
                }
            }
        }
    }
}

fn local_item(path: &Path) -> anyhow::Result<Item> {
    local_tree(path, &mut Vec::new())
}

/// `above` holds the folders between the item and `path`, by disk and
/// inode, so a link back to one of them is refused rather than followed
/// for ever.
fn local_tree(path: &Path, above: &mut Vec<(u64, u64)>) -> anyhow::Result<Item> {
    use std::os::unix::fs::MetadataExt as _;
    // Follows links, so a linked folder is copied as a folder.
    let meta = std::fs::metadata(path)?;
    let mut linked = false;
    let children = if meta.is_dir() {
        let id = (meta.dev(), meta.ino());
        if above.contains(&id) {
            anyhow::bail!("“{}” links to a folder it is inside.", mtp::name_of(path));
        }
        above.push(id);
        let mut children = Vec::new();
        for child in std::fs::read_dir(path)? {
            let child = child?;
            let item = local_tree(&child.path(), above)?;
            linked |= item.linked || child.file_type()?.is_symlink();
            children.push(item);
        }
        above.pop();
        Some(children)
    } else {
        None
    };
    Ok(Item {
        name: mtp::name_of(path),
        path: path.to_owned(),
        handle: None,
        size: meta.len(),
        modified: meta.modified().ok(),
        children,
        linked,
    })
}

fn device_item(place: &Place) -> anyhow::Result<Item> {
    let handle = place.handle.context("A storage can’t be copied.")?;
    let info = block_on(place.storage.get_object_info(handle)).map_err(|e| place.fail(e))?;
    let dir = place.path.parent().unwrap_or(Path::new(mtp::ROOT));
    device_tree(place, mtp::entry(dir, &info), handle)
}

fn device_tree(
    place: &Place,
    entry: crate::fs::Entry,
    handle: ObjectHandle,
) -> anyhow::Result<Item> {
    let children = if entry.is_dir() {
        let objects =
            block_on(place.storage.list_objects(Some(handle))).map_err(|e| place.fail(e))?;
        let children = objects
            .iter()
            .map(|object| device_tree(place, mtp::entry(&entry.path, object), object.handle))
            .collect::<anyhow::Result<_>>()?;
        Some(children)
    } else {
        None
    };
    Ok(Item {
        name: entry.name,
        path: entry.path,
        handle: Some(handle),
        size: entry.size,
        modified: entry.modified,
        children,
        linked: false,
    })
}

/// Sends `item` into `target` under `name`. `source` is the device it is on,
/// if it is on one. Returns the new object's handle when the target is a
/// device.
fn transfer(
    item: &Item,
    source: Option<&Place>,
    target: Target<'_>,
    name: &str,
    mode: Mode,
    progress: &Progress,
) -> anyhow::Result<Option<ObjectHandle>> {
    if progress.cancelled() {
        return Err(Cancelled.into());
    }
    if let (None, Target::Local(dir)) = (source, target) {
        copy_local(item, &dir.join(name), mode, progress)?;
        return Ok(None);
    }
    let Some(children) = &item.children else {
        progress.begin_file(&item.name);
        let made = match (source, target) {
            (None, Target::Local(_)) => unreachable!("copied by copy_local"),
            (Some(from), Target::Local(dir)) => {
                download(from, item, &dir.join(name), progress)?;
                None
            }
            (None, Target::Device(storage, parent)) => {
                Some(upload(storage, parent, name, item, progress)?)
            }
            (Some(_), Target::Device(..)) => bail!("The device copies its own files."),
        };
        if mode == Mode::Move {
            remove(item, source)?;
        }
        progress.end_files(1);
        return Ok(made);
    };

    let inside;
    let (target, made) = match target {
        Target::Local(dir) => {
            inside = dir.join(name);
            std::fs::create_dir(&inside)?;
            (Target::Local(&inside), None)
        }
        Target::Device(storage, parent) => {
            let handle = block_on(storage.create_folder(parent, name)).map_err(mtp::explain)?;
            (Target::Device(storage, Some(handle)), Some(handle))
        }
    };
    for child in children {
        transfer(child, source, target, &child.name, mode, progress)
            .with_context(|| format!("“{}”", child.name))?;
    }
    if mode == Mode::Move {
        remove(item, source)?;
    }
    Ok(made)
}

/// Removes an original that has been moved. Folders are empty by now.
fn remove(item: &Item, source: Option<&Place>) -> anyhow::Result<()> {
    match (source, item.handle) {
        (Some(from), Some(handle)) => {
            block_on(from.storage.delete(handle)).map_err(|e| from.fail(e))
        }
        _ if item.children.is_some() => Ok(std::fs::remove_dir(&item.path)?),
        _ => Ok(std::fs::remove_file(&item.path)?),
    }
}

/// Why an item did not arrive, in plain words. A file inside a folder is
/// named ahead of the reason.
fn reason(error: &anyhow::Error) -> String {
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

/// True when both are on one disk, so a move between them is a rename.
fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let disk = |path: &Path| std::fs::metadata(path).map(|meta| meta.dev()).ok();
    disk(a).is_some() && disk(a) == disk(b)
}

/// Where a file is written until it is complete, so an interrupted copy
/// never looks finished.
fn partial_path(to: &Path) -> PathBuf {
    to.with_file_name(format!(".{}.seer-partial", mtp::name_of(to)))
}

/// Copies or moves a file or folder on the Mac to `to`.
fn copy_local(item: &Item, to: &Path, mode: Mode, progress: &Progress) -> anyhow::Result<()> {
    let folder = item.children.is_some() && !item.linked;
    if mode == Mode::Copy && folder && clone_folder(&item.path, to) {
        progress.begin_file(&item.name);
        progress.add(item.bytes());
        progress.end_files(item.files());
        return Ok(());
    }
    let mut folders = Vec::new();
    let mut files = Vec::new();
    list_local(item, to.to_owned(), Vec::new(), &mut folders, &mut files);
    // Folders first, so every file has somewhere to land.
    for (_, to, trail) in &folders {
        std::fs::create_dir(to).map_err(|e| inside(e.into(), trail))?;
    }
    let next = AtomicUsize::new(0);
    let copied = AtomicUsize::new(0);
    let failed = Mutex::new(None);
    let big = Mutex::new(());
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(files.len()) {
            scope.spawn(|| {
                while let Some((file, to, trail)) = files.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    if progress.cancelled() || lock(&failed).is_some() {
                        break;
                    }
                    let _turn = (file.size >= BIG_FILE).then(|| lock(&big));
                    progress.begin_file(&file.name);
                    let result = copy_file(&file.path, file.size, to, progress).and_then(|()| {
                        if mode == Mode::Move {
                            std::fs::remove_file(&file.path)?;
                        }
                        Ok(())
                    });
                    match result {
                        Ok(()) => {
                            progress.end_files(1);
                            copied.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            lock(&failed).get_or_insert(inside(e, trail));
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = lock(&failed).take() {
        return Err(e);
    }
    if copied.into_inner() < files.len() {
        return Err(Cancelled.into());
    }
    if mode == Mode::Move {
        // Innermost first, each empty by now.
        for (folder, _, trail) in folders.iter().rev() {
            std::fs::remove_dir(&folder.path).map_err(|e| inside(e.into(), trail))?;
        }
    }
    Ok(())
}

/// Something inside an item being copied on the Mac, where it goes, and the
/// names from the item down to it, for saying which one failed.
type Placed<'a> = (&'a Item, PathBuf, Vec<&'a str>);

/// Lists the folders to make, each ahead of what is in it, and the files.
fn list_local<'a>(
    item: &'a Item,
    to: PathBuf,
    trail: Vec<&'a str>,
    folders: &mut Vec<Placed<'a>>,
    files: &mut Vec<Placed<'a>>,
) {
    let Some(children) = &item.children else {
        files.push((item, to, trail));
        return;
    };
    folders.push((item, to.clone(), trail.clone()));
    for child in children {
        let mut inner = trail.clone();
        inner.push(&child.name);
        list_local(child, to.join(&child.name), inner, folders, files);
    }
}

/// Names the file or folder that failed ahead of the reason, as “a”: “b”.
fn inside(error: anyhow::Error, trail: &[&str]) -> anyhow::Error {
    trail
        .iter()
        .rev()
        .fold(error, |error, name| error.context(format!("“{name}”")))
}

/// Clones a whole folder in one call, which on one APFS disk takes about as
/// long as cloning one file does. Straight to its name, since a locked
/// folder can't be renamed; whatever a failed clone made there is removed.
/// False when it can't, as across disks.
fn clone_folder(from: &Path, to: &Path) -> bool {
    match clone(from, to) {
        Ok(()) => true,
        // Not this copy's to remove.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(_) => {
            std::fs::remove_dir_all(to).ok();
            false
        }
    }
}

/// Copies one file on the Mac: a clone on one APFS disk, otherwise the data.
fn copy_file(from: &Path, size: u64, to: &Path, progress: &Progress) -> anyhow::Result<()> {
    if clone(from, to).is_ok() {
        progress.add(size);
        return Ok(());
    }
    copy_data(from, to, progress)
}

/// Asks the file system for a copy that shares the original's blocks, with
/// its dates, permissions and attributes. Fails across disks or on a disk
/// that is not APFS.
fn clone(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let path = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
        let (from, to) = (path(from)?, path(to)?);
        // SAFETY: both are valid NUL-terminated paths that outlive the call.
        match unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), 0) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (from, to);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Reads one file and writes another, reporting as it goes. The data goes
/// to a hidden partial file, so an interrupted copy never looks complete.
/// Plain reads and writes keep up with copyfile(3) and, on data not already
/// in memory, outpace it, as its reads are small.
fn copy_data(from: &Path, to: &Path, progress: &Progress) -> anyhow::Result<()> {
    let partial = partial_path(to);
    let mut source = std::fs::File::open(from)?;
    let result = (|| -> anyhow::Result<std::fs::File> {
        let mut file = std::fs::File::create(&partial)?;
        let mut chunk = vec![0u8; COPY_CHUNK];
        loop {
            let read = source.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            file.write_all(&chunk[..read])?;
            progress.add(read as u64);
            if progress.cancelled() {
                return Err(Cancelled.into());
            }
        }
        copy_attributes(&source, &file, Attributes::Extended);
        std::fs::rename(&partial, to)?;
        Ok(file)
    })();
    match result {
        Ok(file) => {
            copy_attributes(&source, &file, Attributes::Rest);
            Ok(())
        }
        Err(e) => {
            std::fs::remove_file(&partial).ok();
            Err(e)
        }
    }
}

/// Which of a file's attributes to carry over to its copy.
#[derive(Clone, Copy)]
enum Attributes {
    /// Tags and other extended attributes.
    Extended,
    /// Dates, permissions, flags and the access list. These wait until the
    /// copy has its name, as a locked file can't be renamed.
    Rest,
}

/// Carries attributes over from one open file to another. Best effort: a
/// disk that can't hold some of them keeps the rest.
fn copy_attributes(from: &std::fs::File, to: &std::fs::File, which: Attributes) {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd as _;
        let flags = match which {
            Attributes::Extended => libc::COPYFILE_XATTR,
            Attributes::Rest => libc::COPYFILE_SECURITY,
        };
        // SAFETY: both descriptors are open for the call, and a null state
        // is allowed.
        unsafe {
            libc::fcopyfile(
                from.as_raw_fd(),
                to.as_raw_fd(),
                std::ptr::null_mut(),
                flags,
            );
        }
    }
    #[cfg(not(target_os = "macos"))]
    if let (Attributes::Rest, Ok(meta)) = (which, from.metadata()) {
        to.set_permissions(meta.permissions()).ok();
        if let Ok(modified) = meta.modified() {
            to.set_modified(modified).ok();
        }
    }
}

/// Streams a file from the device to `to`, through a hidden partial file so
/// an interrupted copy never looks complete.
fn download(from: &Place, item: &Item, to: &Path, progress: &Progress) -> anyhow::Result<()> {
    let handle = item.handle.context("Not on a device.")?;
    let partial = partial_path(to);
    let result = block_on(async {
        let mut incoming = from
            .storage
            .download(handle, ByteRange::Full)
            .await
            .map_err(|e| from.fail(e))?;
        let mut file = std::fs::File::create(&partial)?;
        let mut written = 0u64;
        let mut copy = async || -> anyhow::Result<()> {
            while let Some(chunk) = incoming.next_chunk().await {
                let chunk = chunk.map_err(|e| from.fail(e))?;
                file.write_all(&chunk)?;
                written += chunk.len() as u64;
                progress.add(chunk.len() as u64);
                if progress.cancelled() {
                    return Err(Cancelled.into());
                }
            }
            Ok(())
        };
        if let Err(e) = copy().await {
            // Leaves the device ready for the next request.
            incoming.cancel(DEFAULT_CANCEL_TIMEOUT).await.ok();
            return Err(e);
        }
        if written != incoming.size() {
            bail!("The device sent {written} of {} bytes.", incoming.size());
        }
        if let Some(modified) = item.modified {
            file.set_modified(modified).ok();
        }
        Ok(())
    });
    match result {
        Ok(()) => Ok(std::fs::rename(&partial, to)?),
        Err(e) => {
            std::fs::remove_file(&partial).ok();
            Err(e)
        }
    }
}

/// Streams a file from disk to the device.
fn upload(
    storage: &Storage,
    parent: Option<ObjectHandle>,
    name: &str,
    item: &Item,
    progress: &Progress,
) -> anyhow::Result<ObjectHandle> {
    let file = std::fs::File::open(&item.path)?;
    let size = file.metadata()?.len();
    let mut info = NewObjectInfo::file(name, size);
    if let Some(date) = item.modified.and_then(mtp::device_time) {
        info = info.with_modified(date);
    }
    let chunks = futures::stream::unfold(file, |mut file| async move {
        let mut chunk = vec![0u8; UPLOAD_CHUNK];
        match file.read(&mut chunk) {
            Ok(0) => None,
            Ok(read) => {
                chunk.truncate(read);
                progress.add(read as u64);
                Some((Ok(Bytes::from(chunk)), file))
            }
            Err(e) => Some((Err(e), file)),
        }
    });
    let sent = block_on(
        storage.upload_with_progress(parent, info, Box::pin(chunks), |_| {
            match progress.cancelled() {
                true => ControlFlow::Break(()),
                false => ControlFlow::Continue(()),
            }
        }),
    );
    sent.map_err(|e| {
        // The device keeps what it received; a broken file helps no one.
        if let Some(partial) = e.partial {
            block_on(storage.delete(partial)).ok();
        }
        match e.source {
            mtp_rs::Error::Cancelled => anyhow!(Cancelled),
            source => mtp::explain(source),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mtp::testing::Phone;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn ok(outcome: &Outcome, done: usize) {
        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.done, done);
    }

    /// Runs a transfer nobody watches, and checks that `done` items arrived.
    fn arrives(sources: &[PathBuf], dest: &Path, mode: Mode, done: usize) {
        ok(&run(sources, dest, mode, &Progress::default()), done);
    }

    #[test]
    fn copies_to_the_device_and_back() {
        let phone = Phone::new("RoundTrip");
        let mac = tempfile::tempdir().unwrap();
        let album = mac.path().join("Album");
        std::fs::create_dir_all(album.join("Disc 1")).unwrap();
        let song: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(album.join("Disc 1/song.flac"), &song).unwrap();
        std::fs::write(album.join("cover.jpg"), b"jpeg").unwrap();
        std::fs::write(mac.path().join("note.txt"), b"hello").unwrap();

        let progress = Progress::default();
        let sources = [album.clone(), mac.path().join("note.txt")];
        ok(&run(&sources, &phone.top, Mode::Copy, &progress), 2);
        assert_eq!(progress.fraction(), 1.);
        let detail = progress.detail();
        assert_eq!((detail.files_done, detail.files_total), (3, 3));
        assert_eq!(detail.name, "note.txt");
        assert_eq!((detail.items, detail.active), (2, None));
        assert_eq!(detail.bytes_done, detail.bytes_total);
        // Every item asked for is reported, not just the one in hand.
        let items = progress.items(0, 10);
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].name.as_str(), items[0].files), ("Album", 2));
        assert_eq!(items[0].bytes_total, song.len() as u64 + 4);
        assert_eq!(
            (items[1].name.as_str(), items[1].bytes_total),
            ("note.txt", 5)
        );
        assert!(
            items
                .iter()
                .all(|i| i.stage == Stage::Done && i.bytes_done == i.bytes_total)
        );
        assert_eq!(progress.items(1, 10).len(), 1);
        let on_phone = phone.dir.path();
        assert_eq!(
            std::fs::read(on_phone.join("Album/Disc 1/song.flac")).unwrap(),
            song
        );
        assert_eq!(std::fs::read(on_phone.join("note.txt")).unwrap(), b"hello");
        assert!(album.exists(), "a copy leaves the original");

        let back = tempfile::tempdir().unwrap();
        // Sent to the device itself, a file lands in its only storage.
        let device = phone.top.parent().unwrap();
        arrives(&[album.join("cover.jpg")], device, Mode::Copy, 1);
        assert!(on_phone.join("cover.jpg").exists());
        std::fs::remove_file(on_phone.join("cover.jpg")).unwrap();

        let sources = [phone.top.join("Album"), phone.top.join("note.txt")];
        arrives(&sources, back.path(), Mode::Copy, 2);
        assert_eq!(
            std::fs::read(back.path().join("Album/Disc 1/song.flac")).unwrap(),
            song
        );
        assert_eq!(
            std::fs::read(back.path().join("Album/cover.jpg")).unwrap(),
            b"jpeg"
        );
        assert_eq!(
            names(back.path()),
            ["Album", "note.txt"],
            "no partial files remain"
        );
    }

    #[test]
    fn moves_remove_the_original() {
        let phone = Phone::new("Move");
        let mac = tempfile::tempdir().unwrap();
        std::fs::create_dir(mac.path().join("Clips")).unwrap();
        std::fs::write(mac.path().join("Clips/a.mp4"), b"aaaa").unwrap();

        let sources = [mac.path().join("Clips")];
        arrives(&sources, &phone.top, Mode::Move, 1);
        assert!(names(mac.path()).is_empty());
        assert_eq!(
            std::fs::read(phone.dir.path().join("Clips/a.mp4")).unwrap(),
            b"aaaa"
        );

        let sources = [phone.top.join("Clips")];
        arrives(&sources, mac.path(), Mode::Move, 1);
        assert_eq!(
            std::fs::read(mac.path().join("Clips/a.mp4")).unwrap(),
            b"aaaa"
        );
        assert!(names(phone.dir.path()).is_empty());
    }

    #[test]
    fn never_overwrites() {
        let phone = Phone::new("Collide");
        let mac = tempfile::tempdir().unwrap();
        std::fs::write(mac.path().join("a.txt"), b"new").unwrap();
        std::fs::write(phone.dir.path().join("A.txt"), b"old").unwrap();

        arrives(&[mac.path().join("a.txt")], &phone.top, Mode::Copy, 1);
        assert_eq!(
            std::fs::read(phone.dir.path().join("A.txt")).unwrap(),
            b"old"
        );
        assert_eq!(
            std::fs::read(phone.dir.path().join("a 2.txt")).unwrap(),
            b"new"
        );

        arrives(&[phone.top.join("A.txt")], mac.path(), Mode::Copy, 1);
        assert_eq!(std::fs::read(mac.path().join("a.txt")).unwrap(), b"new");
        assert_eq!(std::fs::read(mac.path().join("A 2.txt")).unwrap(), b"old");
    }

    #[test]
    fn moves_and_copies_within_the_device() {
        let phone = Phone::new("Within");
        std::fs::create_dir(phone.dir.path().join("Download")).unwrap();
        std::fs::create_dir(phone.dir.path().join("Movies")).unwrap();
        std::fs::write(phone.dir.path().join("Download/film.mkv"), b"film").unwrap();

        let film = phone.top.join("Download/film.mkv");
        let movies = phone.top.join("Movies");
        arrives(std::slice::from_ref(&film), &movies, Mode::Copy, 1);
        assert!(phone.dir.path().join("Download/film.mkv").exists());
        assert_eq!(
            std::fs::read(phone.dir.path().join("Movies/film.mkv")).unwrap(),
            b"film"
        );

        // The name is taken now, and the device cannot rename as it copies.
        let again = run(
            std::slice::from_ref(&film),
            &movies,
            Mode::Move,
            &Progress::default(),
        );
        assert_eq!(again.failed.len(), 1);
        assert!(phone.dir.path().join("Download/film.mkv").exists());

        arrives(&[film], &phone.top, Mode::Move, 1);
        assert!(phone.dir.path().join("film.mkv").exists());
        assert!(!phone.dir.path().join("Download/film.mkv").exists());
    }

    #[test]
    fn local_copy_and_move() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::create_dir_all(from.join("sub")).unwrap();
        std::fs::create_dir(&to).unwrap();
        std::fs::write(from.join("sub/x.bin"), b"x").unwrap();

        arrives(&[from.join("sub")], &to, Mode::Copy, 1);
        arrives(&[from.join("sub")], &to, Mode::Move, 1);
        assert_eq!(names(&to), ["sub", "sub 2"]);
        assert!(names(&from).is_empty());

        let inside = run(
            std::slice::from_ref(&to),
            &to.join("sub"),
            Mode::Copy,
            &Progress::default(),
        );
        assert_eq!(inside.failed.len(), 1);
    }

    #[test]
    fn cancelling_leaves_nothing_half_done() {
        let phone = Phone::new("Cancel");
        let mac = tempfile::tempdir().unwrap();
        std::fs::write(phone.dir.path().join("big.bin"), vec![7u8; 4_000_000]).unwrap();

        let progress = Progress::default();
        progress.cancel();
        let outcome = run(
            &[phone.top.join("big.bin")],
            mac.path(),
            Mode::Move,
            &progress,
        );
        assert!(outcome.cancelled);
        assert!(names(mac.path()).is_empty());
        assert!(phone.dir.path().join("big.bin").exists());
    }

    /// Needs a phone plugged in and sharing files. Writes one file to its
    /// Download folder and removes it again. Run with
    /// `cargo test -p seer-core --release -- --ignored --nocapture device_speed`.
    #[test]
    #[ignore = "timing, and needs a real device"]
    fn device_speed() {
        const SIZE: usize = 256 << 20;
        let device = mtp::devices()
            .into_iter()
            .next()
            .expect("a device is connected");
        let storage = mtp::list_dir(&device.path).unwrap().remove(0).path;
        let download = storage.join("Download");

        let start = std::time::Instant::now();
        let listed = mtp::list_dir(&download).unwrap().len();
        println!("listed {listed} items in {:?}", start.elapsed());

        let mac = tempfile::tempdir().unwrap();
        let file = mac.path().join("seer-speed-test.bin");
        let data: Vec<u8> = (0..SIZE as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        std::fs::write(&file, &data).unwrap();
        let rate = |start: std::time::Instant| SIZE as f64 / 1e6 / start.elapsed().as_secs_f64();

        let start = std::time::Instant::now();
        arrives(&[file], &download, Mode::Move, 1);
        println!("to the device: {:.1} MB/s", rate(start));

        let on_device = download.join("seer-speed-test.bin");
        let start = std::time::Instant::now();
        arrives(&[on_device], mac.path(), Mode::Move, 1);
        println!("from the device: {:.1} MB/s", rate(start));

        assert!(std::fs::read(mac.path().join("seer-speed-test.bin")).unwrap() == data);
        assert!(
            !mtp::list_dir(&download)
                .unwrap()
                .iter()
                .any(|e| e.name == "seer-speed-test.bin")
        );
    }

    /// Times copies and moves on the Mac against the system's own tools.
    /// Makes about 2.6 GB of files, and a 4 GB HFS+ disk in memory as the
    /// other disk, and removes both. A disk image kept in a file is no good
    /// for this: its own writes to the startup disk swamp what is measured.
    /// Run with
    /// `cargo test -p seer-core --release -- --ignored --nocapture copy_speed`.
    #[test]
    #[ignore = "timing, and makes gigabytes of files"]
    fn copy_speed() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        fn fill(path: &Path, size: usize, mut seed: u64) {
            let mut data = vec![0u8; size];
            for word in data.chunks_mut(8) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                word.copy_from_slice(&seed.to_le_bytes()[..word.len()]);
            }
            std::fs::write(path, data).unwrap();
        }
        fn shell(program: &str, args: &[&Path]) {
            let status = Command::new(program).args(args).status().unwrap();
            assert!(status.success(), "{program} failed");
        }
        fn empty(dir: &Path) {
            std::fs::remove_dir_all(dir).ok();
            std::fs::create_dir_all(dir).unwrap();
            shell("sync", &[]);
        }
        /// The best of three runs of each, taking turns, each into an empty
        /// `dest`. Seer's result is checked, untimed.
        fn race(
            dest: &Path,
            prepare: impl Fn(),
            ours: impl Fn(),
            check: impl Fn(),
            theirs: impl Fn(),
        ) -> (Duration, Duration) {
            let time = |f: &dyn Fn(), check: &dyn Fn()| {
                empty(dest);
                prepare();
                shell("sync", &[]);
                let start = Instant::now();
                f();
                let took = start.elapsed();
                check();
                shell("sync", &[]);
                took
            };
            (0..3)
                .map(|_| (time(&ours, &check), time(&theirs, &|| {})))
                .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
                .unwrap()
        }
        struct Disk(String, PathBuf);
        impl Drop for Disk {
            fn drop(&mut self) {
                Command::new("umount").arg("-f").arg(&self.1).status().ok();
                Command::new("diskutil")
                    .args(["eject", "force", &self.0])
                    .status()
                    .ok();
            }
        }

        let work = tempfile::tempdir().unwrap();
        let fixtures = work.path().join("fixtures");
        let (big, small, medium) = (
            fixtures.join("big.mov"),
            fixtures.join("small"),
            fixtures.join("medium"),
        );
        std::fs::create_dir_all(&medium).unwrap();
        fill(&big, 1536 << 20, 1);
        for i in 0..5000 {
            let dir = small.join(format!("{}/{}", i / 500, i / 50 % 10));
            std::fs::create_dir_all(&dir).unwrap();
            fill(&dir.join(format!("{i}.jpg")), 20 << 10, i + 2);
        }
        for i in 0..50 {
            fill(&medium.join(format!("{i}.mov")), 20 << 20, i + 9000);
        }

        let attached = Command::new("hdiutil")
            .args(["attach", "-nomount", "ram://8388608"])
            .output()
            .unwrap();
        let device = String::from_utf8(attached.stdout)
            .unwrap()
            .trim()
            .to_owned();
        assert!(device.starts_with("/dev/disk"), "no disk in memory");
        let mount = work.path().join("SeerBench");
        std::fs::create_dir(&mount).unwrap();
        let _disk = Disk(device.clone(), mount.clone());
        shell(
            "newfs_hfs",
            &[Path::new("-v"), Path::new("SeerBench"), Path::new(&device)],
        );
        let mounted = Command::new("mount")
            .args(["-t", "hfs", "-o", "nobrowse", &device])
            .arg(&mount)
            .status()
            .unwrap();
        assert!(mounted.success());
        // Spotlight indexing it would be timed too.
        std::fs::write(mount.join(".metadata_never_index"), b"").unwrap();

        let here = work.path().join("here");
        let there = mount.join("there");
        let moving = work.path().join("moving");
        let seer = |source: &Path, dest: &Path, mode: Mode| {
            let progress = Progress::default();
            ok(&run(&[source.to_owned()], dest, mode, &progress), 1);
            assert_eq!(progress.fraction(), 1.);
        };
        println!("\n{:<14} {:<18} {:>8} {:>8}", "", "", "Seer", "system");
        for (case, source) in [
            ("1 × 1.5 GB", &big),
            ("5000 × 20 KB", &small),
            ("50 × 20 MB", &medium),
        ] {
            let name = source.file_name().unwrap();
            let moved = moving.join(name);
            let fresh = || {
                empty(&moving);
                shell("cp", &[Path::new("-cR"), source, &moving]);
            };
            let rows = [
                (
                    "copy, same disk",
                    "cp -c",
                    race(
                        &here,
                        || {},
                        || seer(source, &here, Mode::Copy),
                        || {},
                        || shell("cp", &[Path::new("-cR"), source, &here]),
                    ),
                ),
                (
                    "copy, other disk",
                    "ditto",
                    race(
                        &there,
                        || {},
                        || seer(source, &there, Mode::Copy),
                        || match source.is_dir() {
                            true => same_tree(source, &there.join(name)),
                            false => assert_eq!(
                                std::fs::metadata(source).unwrap().len(),
                                std::fs::metadata(there.join(name)).unwrap().len()
                            ),
                        },
                        || shell("ditto", &[source, &there.join(name)]),
                    ),
                ),
                (
                    "move, other disk",
                    "mv",
                    race(
                        &there,
                        fresh,
                        || seer(&moved, &there, Mode::Move),
                        || {},
                        || shell("mv", &[&moved, &there]),
                    ),
                ),
            ];
            for (what, tool, (ours, theirs)) in rows {
                println!(
                    "{case:<14} {what:<18} {:>6}ms {:>6}ms  ({tool})",
                    ours.as_millis(),
                    theirs.as_millis()
                );
            }
        }
    }

    #[test]
    fn reports_each_item_as_it_goes() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir(&to).unwrap();
        std::fs::write(from.join("a.bin"), b"aaa").unwrap();
        std::fs::write(to.join("stays.bin"), b"s").unwrap();

        // One arrives, one is missing, one is already where it is going.
        let progress = Progress::default();
        let sources = [
            from.join("a.bin"),
            from.join("gone.bin"),
            to.join("stays.bin"),
        ];
        let outcome = run(&sources, &to, Mode::Move, &progress);
        assert_eq!((outcome.done, outcome.failed.len()), (1, 1));
        let stages: Vec<Stage> = progress.items(0, 3).into_iter().map(|i| i.stage).collect();
        assert_eq!(stages[0], Stage::Done);
        assert_eq!(
            stages[1],
            Stage::Failed("It is no longer there. It may have been moved or deleted.".into())
        );
        assert_eq!(stages[2], Stage::Skipped);
        // Nothing was read for a rename, so the bar goes by files.
        assert_eq!(progress.fraction(), 1.);

        // Before anything has run, every item is listed as waiting.
        let cancelled = Progress::default();
        cancelled.cancel();
        run(&sources, &to, Mode::Copy, &cancelled);
        assert!(
            cancelled
                .items(0, 3)
                .iter()
                .all(|i| i.stage == Stage::Waiting)
        );
    }

    #[test]
    fn streams_a_copy_that_cannot_be_cloned() {
        let dir = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..9_000_000u32).map(|i| (i % 253) as u8).collect();
        let source = dir.path().join("film.mkv");
        std::fs::write(&source, &data).unwrap();
        let then = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let file = std::fs::File::options().write(true).open(&source).unwrap();
        file.set_modified(then).unwrap();
        drop(file);
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o640)).unwrap();
        let tag = |path: &Path| {
            let path = c_path(path);
            let mut value = [0u8; 16];
            // SAFETY: valid paths and buffers that outlive each call.
            unsafe {
                libc::setxattr(
                    c_path(&source).as_ptr(),
                    c"com.example.seer".as_ptr(),
                    b"kept".as_ptr().cast(),
                    4,
                    0,
                    0,
                );
                let read = libc::getxattr(
                    path.as_ptr(),
                    c"com.example.seer".as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                    0,
                    0,
                );
                value[..read.max(0) as usize].to_vec()
            }
        };
        assert_eq!(tag(&source), b"kept");

        // A name that is taken stops a clone, as another disk would.
        let target = dir.path().join("copy.mkv");
        std::fs::write(&target, b"in the way").unwrap();
        assert!(clone(&source, &target).is_err());
        std::fs::remove_file(&target).unwrap();

        // Reading and writing is what runs across disks, and it carries
        // everything over.
        let progress = Progress::default();
        copy_data(&source, &target, &progress).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);
        let meta = std::fs::metadata(&target).unwrap();
        assert_eq!(meta.modified().unwrap(), then);
        assert_eq!(meta.permissions().mode() & 0o777, 0o640);
        assert_eq!(tag(&target), b"kept");
        assert_eq!(progress.detail().bytes_done, data.len() as u64);

        // Stopped part-way, it leaves nothing behind.
        let stopped = Progress::default();
        stopped.cancel();
        let other = dir.path().join("other.mkv");
        let error = copy_data(&source, &other, &stopped).unwrap_err();
        assert!(error.is::<Cancelled>());
        let got = stopped.detail().bytes_done;
        assert!(got > 0 && got < data.len() as u64, "stopped after {got}");
        assert_eq!(names(dir.path()), ["copy.mkv", "film.mkv"]);

        // A locked file is copied locked, which must wait until it has its
        // name.
        set_locked(&source, true);
        let locked = dir.path().join("locked.mkv");
        copy_data(&source, &locked, &Progress::default()).unwrap();
        assert_eq!(std::fs::read(&locked).unwrap(), data);
        assert!(is_locked(&locked));
        assert_eq!(
            std::fs::metadata(&locked).unwrap().modified().unwrap(),
            then
        );
        set_locked(&locked, false);
        set_locked(&source, false);

        // On one APFS disk the same copy is a clone.
        let cloned = dir.path().join("clone.mkv");
        let progress = Progress::default();
        copy_file(&source, data.len() as u64, &cloned, &progress).unwrap();
        assert_eq!(std::fs::read(&cloned).unwrap(), data);
        assert_eq!(progress.detail().bytes_done, data.len() as u64);
    }

    fn c_path(path: &Path) -> std::ffi::CString {
        use std::os::unix::ffi::OsStrExt as _;
        std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap()
    }

    /// Locks or unlocks a file or folder, as Finder's Get Info does.
    fn set_locked(path: &Path, on: bool) {
        let flags = if on { libc::UF_IMMUTABLE } else { 0 };
        // SAFETY: a valid NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::chflags(c_path(path).as_ptr(), flags) }, 0);
    }

    fn is_locked(path: &Path) -> bool {
        use std::os::macos::fs::MetadataExt as _;
        std::fs::metadata(path).unwrap().st_flags() & libc::UF_IMMUTABLE != 0
    }

    /// A tree of small files in nested folders, with its file count.
    fn tree(root: &Path) -> u64 {
        for i in 0..300u32 {
            let dir = root.join(format!("{}/{}", i / 100, i / 10 % 10));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{i}.jpg")),
                i.to_le_bytes().repeat(i as usize),
            )
            .unwrap();
        }
        300
    }

    fn same_tree(a: &Path, b: &Path) {
        assert_eq!(names(a), names(b));
        for name in names(a) {
            let (a, b) = (a.join(&name), b.join(&name));
            match a.is_dir() {
                true => same_tree(&a, &b),
                false => assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap()),
            }
        }
    }

    fn all_done(progress: &Progress, files: u64) {
        let detail = progress.detail();
        assert_eq!((detail.files_done, detail.files_total), (files, files));
        assert_eq!(detail.bytes_done, detail.bytes_total);
        assert_eq!(detail.active, None);
        assert_eq!(progress.fraction(), 1.);
        assert!(
            progress
                .items(0, 10)
                .iter()
                .all(|i| i.stage == Stage::Done && i.bytes_done == i.bytes_total)
        );
    }

    #[test]
    fn clones_a_whole_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("Album"), dir.path().join("to"));
        let files = tree(&from);
        std::fs::create_dir_all(to.join("album")).unwrap();

        let progress = Progress::default();
        ok(
            &run(std::slice::from_ref(&from), &to, Mode::Copy, &progress),
            1,
        );
        assert_eq!(names(&to), ["Album 2", "album"]);
        assert!(
            names(&to.join("album")).is_empty(),
            "the taken one is untouched"
        );
        same_tree(&from, &to.join("Album 2"));
        assert_eq!(names(&from), ["0", "1", "2"], "a copy leaves the original");
        all_done(&progress, files);

        // That was one clone. A locked folder clones too, and a name that
        // has been taken since is left alone.
        set_locked(&from, true);
        assert!(clone_folder(&from, &to.join("Again")));
        same_tree(&from, &to.join("Again"));
        assert!(is_locked(&to.join("Again")));
        set_locked(&to.join("Again"), false);
        set_locked(&from, false);
        assert!(!clone_folder(&from, &to.join("album")));
        assert!(names(&to.join("album")).is_empty());
    }

    #[test]
    fn a_link_back_into_its_own_folder_fails_instead_of_looping() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("Loop");
        std::fs::create_dir_all(from.join("inner")).unwrap();
        std::os::unix::fs::symlink(&from, from.join("inner/back")).unwrap();
        let to = dir.path().join("To");
        std::fs::create_dir(&to).unwrap();
        let outcome = run(
            std::slice::from_ref(&from),
            &to,
            Mode::Copy,
            &Progress::default(),
        );
        assert!(!outcome.failed.is_empty(), "{outcome:?}");
        assert!(from.join("inner/back").exists());
    }

    #[test]
    fn copies_many_files_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("Album"), dir.path().join("to"));
        let files = tree(&from) + 1;
        std::fs::create_dir(&to).unwrap();
        // A link inside stops a whole-folder clone, and is copied as the file
        // it points to.
        std::fs::write(dir.path().join("elsewhere.txt"), b"linked").unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere.txt"), from.join("0/link.txt"))
            .unwrap();

        let progress = Progress::default();
        ok(
            &run(std::slice::from_ref(&from), &to, Mode::Copy, &progress),
            1,
        );
        same_tree(&from, &to.join("Album"));
        let copied = to.join("Album/0/link.txt");
        assert!(!std::fs::symlink_metadata(&copied).unwrap().is_symlink());
        all_done(&progress, files);

        // A move removes each original after its copy, then the folders.
        let item = local_item(&to.join("Album")).unwrap();
        let moved = dir.path().join("moved");
        copy_local(&item, &moved, Mode::Move, &Progress::default()).unwrap();
        same_tree(&from, &moved);
        assert_eq!(names(&to), Vec::<String>::new());

        // A file that can't be read is named, inside its folder.
        let locked = moved.join("2/5/250.jpg");
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let item = local_item(&moved).unwrap();
        let error =
            copy_local(&item, &to.join("again"), Mode::Move, &Progress::default()).unwrap_err();
        assert_eq!(
            reason(&error),
            "“2”: “5”: “250.jpg”: Seer doesn’t have permission. Allow access in System Settings › Privacy & Security › Files and Folders."
        );
        assert!(
            moved.join("2/5").exists(),
            "a folder is kept until it is empty"
        );
    }
}
