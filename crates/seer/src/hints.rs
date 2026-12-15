//! What the tools would change among a folder's videos: the counts on the
//! lens bar and the inspector's suggestions, from the tools' own rules.

use crate::library::Library;
use seer_core::fs::{Entry, Kind};
use seer_core::{naming, reencode, titles};
use std::cell::RefCell;
use std::path::{Path, PathBuf};

/// Videos whose file name could be tidier, whose stream names need
/// fixing, and that a re-encode with the default rules would shrink.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Counts {
    pub names: usize,
    pub streams: usize,
    pub smaller: usize,
}

impl Counts {
    pub fn any(self) -> bool {
        self.names + self.streams + self.smaller > 0
    }

    fn of(entries: &[Entry], library: &Library) -> Counts {
        let rules = reencode::Options::default();
        let mut counts = Counts::default();
        for entry in entries.iter().filter(|e| e.kind == Kind::Video) {
            counts.names += usize::from(naming::suggest(&entry.name).is_some());
            if let Some(info) = library.info(&entry.path) {
                counts.streams += usize::from(!titles::review(info).is_empty());
                counts.smaller += usize::from(reencode::plan(info, entry.size, &rules).proposed());
            }
        }
        counts
    }
}

/// A folder's [`Counts`], kept until its listing or what has been read of
/// its videos changes, so a frame doesn't work them out again.
#[derive(Default)]
pub struct Cache(RefCell<Option<(Key, Counts)>>);

/// The folder, how many items it lists and how many of its videos are read.
type Key = (PathBuf, usize, usize);

impl Cache {
    pub fn counts(&self, dir: &Path, entries: &[Entry], library: &Library) -> Counts {
        let read = entries
            .iter()
            .filter(|e| e.kind == Kind::Video && library.info(&e.path).is_some())
            .count();
        let key = (dir.to_owned(), entries.len(), read);
        if let Some((kept, counts)) = self.0.borrow().as_ref()
            && *kept == key
        {
            return *counts;
        }
        let counts = Counts::of(entries, library);
        *self.0.borrow_mut() = Some((key, counts));
        counts
    }
}
