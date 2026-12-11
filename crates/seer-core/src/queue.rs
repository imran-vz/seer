//! The re-encode queue: which files are to be re-encoded, and how far each
//! has got, kept on disk so that a quit, a crash, a power cut or an
//! unplugged disk loses at most the encode in hand.
//!
//! [`run`] takes each file through its stages. The original is read where
//! it is. The new file is written in a working folder on the startup disk
//! when that has room (never more than the original's size is needed,
//! since an encode that grows that large is stopped), and beside the
//! original otherwise. It is checked, brought back beside the original,
//! and only then swapped in, the original going to the Trash.
//!
//! Every stage is written down before it is begun, so the next [`run`]
//! knows what it finds: an encode cut short is begun again, a finished one
//! is brought back without being encoded twice, and a swap cut short is
//! finished from whichever file is there. A file is remembered by its
//! disk's identity and its path within the disk ([`crate::volume`]); while
//! its disk is away it waits, and nothing is lost. A file renamed or moved
//! while it waits, or while it is encoded, is followed ([`locate`]): it is
//! found again by its size and the second it was last changed, which a
//! rename keeps, in its own folder or a folder beside it.
//!
//! The queue is worked through by a process of its own (`crate::worker`),
//! so a re-encode goes on when the app is quit. Each time through is a
//! [`Run`], kept in the same database: its files, how far it has got, how
//! it ended, and what the app has asked of it (pause, end after the file
//! in hand, stop). The app reads it to show the run, and the worker reads
//! what is asked. The app asks for a worker through the database too
//! ([`Queue::ask_for_worker`]), so the worker that starts, or one already
//! running, knows it was wanted.

use crate::bitrate::Cancelled;
use crate::job::{self, ItemStatus, Outcome, Progress, Snapshot};
use crate::priority;
use crate::remux::partial_path;
use crate::transcode::{self, Encoder, NotSmaller, Recipe};
use crate::volume::{self, Volume};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// How far a file has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Not begun, or begun and put back.
    Waiting,
    /// The new file is being written.
    Encoding,
    /// The new file is whole and checked, and not yet beside the original.
    Encoded,
    /// The new file is being brought from the working folder.
    CopyingBack,
    /// The new file is beside the original, about to take its place.
    Swapping,
    /// The new file is in the original's place.
    Done,
    /// Left as it was, on purpose: there was nothing to gain.
    Skipped,
    /// Left as it was, because something went wrong.
    Failed,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Stage::Waiting => "waiting",
            Stage::Encoding => "encoding",
            Stage::Encoded => "encoded",
            Stage::CopyingBack => "copying-back",
            Stage::Swapping => "swapping",
            Stage::Done => "done",
            Stage::Skipped => "skipped",
            Stage::Failed => "failed",
        }
    }

    fn named(name: &str) -> Stage {
        match name {
            "encoding" => Stage::Encoding,
            "encoded" => Stage::Encoded,
            "copying-back" => Stage::CopyingBack,
            "swapping" => Stage::Swapping,
            "done" => Stage::Done,
            "skipped" => Stage::Skipped,
            "failed" => Stage::Failed,
            _ => Stage::Waiting,
        }
    }

    /// Whether nothing more will be done to the file.
    pub fn ended(self) -> bool {
        matches!(self, Stage::Done | Stage::Skipped | Stage::Failed)
    }
}

/// One file in the queue.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: i64,
    /// The identity of the disk the file is on, and the disk's name.
    pub volume: String,
    pub volume_name: String,
    /// The file's path within its disk.
    pub path: PathBuf,
    pub recipe: Recipe,
    /// The original's size and the second it was last changed, as they
    /// were when it was queued. A file that has changed since is left alone.
    pub size: u64,
    pub modified: i64,
    pub stage: Stage,
    /// The new file, while there is one that is not yet in place.
    pub work: Option<PathBuf>,
    /// Whether `work` is in the working folder rather than beside the
    /// original.
    pub staged: bool,
    /// The new file's size, once it is whole.
    pub new_size: Option<u64>,
    /// Why it was skipped or failed, or what it is waiting for.
    pub note: Option<String>,
    /// About how many seconds its encode should take, once worked out.
    pub estimate: Option<u64>,
    /// How many seconds its encode took, once done in one go.
    pub took: Option<u64>,
}

impl Entry {
    /// Where the original is now. `None` while its disk is away.
    pub fn location(&self) -> Option<PathBuf> {
        Volume::mounted(&self.volume).map(|volume| volume.mount.join(&self.path))
    }

    /// The file's name.
    pub fn name(&self) -> String {
        crate::mtp::name_of(&self.path)
    }
}

/// The queue, kept in SQLite.
pub struct Queue {
    db: Mutex<Connection>,
}

const COLUMNS: &str = "id, volume, volume_name, path, recipe, size, modified, stage, work, \
                       staged, new_size, note, estimate, took";

impl Queue {
    pub fn open(file: &Path) -> Result<Queue> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Queue::with(Connection::open(file)?)
    }

    pub fn in_memory() -> Result<Queue> {
        Queue::with(Connection::open_in_memory()?)
    }

    fn with(db: Connection) -> Result<Queue> {
        // The app and the worker share the file; each waits its turn to
        // write rather than failing.
        db.busy_timeout(BUSY)?;
        // A stage must be on disk before the work it names is begun.
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS queue (
                 id          INTEGER PRIMARY KEY AUTOINCREMENT,
                 volume      TEXT NOT NULL,
                 volume_name TEXT NOT NULL,
                 path        TEXT NOT NULL,
                 recipe      TEXT NOT NULL,
                 size        INTEGER NOT NULL,
                 modified    INTEGER NOT NULL,
                 stage       TEXT NOT NULL,
                 work        TEXT,
                 staged      INTEGER NOT NULL DEFAULT 0,
                 new_size    INTEGER,
                 note        TEXT,
                 estimate    INTEGER,
                 took        INTEGER
             );
             CREATE TABLE IF NOT EXISTS runs (
                 id       INTEGER PRIMARY KEY AUTOINCREMENT,
                 pid      INTEGER NOT NULL,
                 started  INTEGER NOT NULL,
                 ended    INTEGER,
                 files    TEXT NOT NULL,
                 progress TEXT,
                 outcome  TEXT,
                 saved    INTEGER NOT NULL DEFAULT 0,
                 pause    INTEGER NOT NULL DEFAULT 0,
                 finish   INTEGER NOT NULL DEFAULT 0,
                 stop     INTEGER NOT NULL DEFAULT 0,
                 seen     INTEGER NOT NULL DEFAULT 0,
                 cut      INTEGER NOT NULL DEFAULT 0,
                 away     TEXT,
                 ask      INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS asks (
                 id    INTEGER PRIMARY KEY CHECK (id = 1),
                 asked INTEGER NOT NULL DEFAULT 0,
                 taken INTEGER NOT NULL DEFAULT 0
             );",
        )?;
        // Written only when missing: opening the queue writes nothing, so
        // it doesn't wait on a worker that is writing.
        let asks: i64 = db.query_row("SELECT COUNT(*) FROM asks", [], |row| row.get(0))?;
        if asks == 0 {
            db.execute("INSERT OR IGNORE INTO asks (id) VALUES (1)", [])?;
        }
        // A queue written before the encode was timed, or before a run
        // said why it ended, gains the columns.
        let columns = [
            ("queue", "estimate", "INTEGER"),
            ("queue", "took", "INTEGER"),
            ("runs", "cut", "INTEGER NOT NULL DEFAULT 0"),
            ("runs", "away", "TEXT"),
            ("runs", "ask", "INTEGER NOT NULL DEFAULT 0"),
        ];
        for (table, column, kind) in columns {
            let has: bool = db.query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info(?1) WHERE name = ?2",
                [table, column],
                |row| row.get(0),
            )?;
            if !has {
                db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
            }
        }
        Ok(Queue { db: Mutex::new(db) })
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        crate::mtp::lock(&self.db)
    }

    #[cfg(test)]
    pub(crate) fn db_for_tests(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db()
    }

    /// Queues the file at `path` to be re-encoded as `recipe` says, and
    /// gives its entry. A file already waiting or under way keeps the
    /// entry it has.
    pub fn add(&self, path: &Path, recipe: &Recipe) -> Result<Entry> {
        let path = path
            .canonicalize()
            .with_context(|| format!("could not read {}", path.display()))?;
        let meta = std::fs::metadata(&path)?;
        let volume = Volume::of(&path)?;
        let relative = volume.relative(&path)?;
        let relative_text = relative.to_string_lossy().into_owned();
        let db = self.db();
        let existing: Option<i64> = db
            .query_row(
                "SELECT id FROM queue WHERE volume = ?1 AND path = ?2
                 AND stage NOT IN ('done', 'skipped', 'failed')",
                params![volume.id, relative_text],
                |row| row.get(0),
            )
            .optional()?;
        let id = match existing {
            Some(id) => id,
            None => {
                db.execute(
                    "INSERT INTO queue (volume, volume_name, path, recipe, size, modified, stage)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'waiting')",
                    params![
                        volume.id,
                        volume.name,
                        relative_text,
                        serde_json::to_string(recipe)?,
                        meta.len() as i64,
                        modified(&meta),
                    ],
                )?;
                db.last_insert_rowid()
            }
        };
        drop(db);
        self.entry(id)?.context("the entry was not kept")
    }

    /// Every entry, in the order they were queued.
    pub fn entries(&self) -> Result<Vec<Entry>> {
        let db = self.db();
        let mut query = db.prepare(&format!("SELECT {COLUMNS} FROM queue ORDER BY id"))?;
        let rows = query.query_map([], read)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The entries still to be dealt with, in the order they were queued.
    pub fn unfinished(&self) -> Result<Vec<Entry>> {
        let mut entries = self.entries()?;
        entries.retain(|entry| !entry.stage.ended());
        Ok(entries)
    }

    pub fn entry(&self, id: i64) -> Result<Option<Entry>> {
        Ok(self
            .db()
            .query_row(
                &format!("SELECT {COLUMNS} FROM queue WHERE id = ?1"),
                [id],
                read,
            )
            .optional()?)
    }

    /// How many bytes smaller the files of `ids` came out, over those
    /// that are done.
    pub fn saved(&self, ids: &[i64]) -> u64 {
        self.entries()
            .unwrap_or_default()
            .iter()
            .filter(|entry| entry.stage == Stage::Done && ids.contains(&entry.id))
            .filter_map(|entry| Some(entry.size.saturating_sub(entry.new_size?)))
            .sum()
    }

    /// Takes an entry off the queue. One that is under way loses the new
    /// file it had so far; its original is untouched.
    pub fn forget(&self, id: i64) -> Result<()> {
        if let Some(entry) = self.entry(id)? {
            discard(&entry);
        }
        self.db().execute("DELETE FROM queue WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Takes every ended entry off the queue.
    pub fn clear_ended(&self) -> Result<()> {
        self.db().execute(
            "DELETE FROM queue WHERE stage IN ('done', 'skipped', 'failed')",
            [],
        )?;
        Ok(())
    }

    /// Writes down that entry `id` is now at `stage`.
    fn set(&self, id: i64, stage: Stage, note: Option<&str>) -> Result<()> {
        self.db().execute(
            "UPDATE queue SET stage = ?2, note = ?3 WHERE id = ?1",
            params![id, stage.name(), note],
        )?;
        Ok(())
    }

    /// Writes down where entry `id`'s new file is, or that it has none.
    /// Says that the original at `from`, waiting or under way, is now at
    /// `to`: renamed or moved by the app. Nothing happens when no entry is
    /// at `from`, or `to` is on another disk.
    pub fn moved(&self, from: &Path, to: &Path) -> Result<()> {
        let volume = Volume::of(to)?;
        let (Ok(from), Ok(to)) = (volume.relative(from), volume.relative(to)) else {
            return Ok(());
        };
        self.db().execute(
            "UPDATE queue SET path = ?3 WHERE volume = ?1 AND path = ?2
             AND stage NOT IN ('done', 'skipped', 'failed', 'swapping')",
            params![volume.id, from.to_string_lossy(), to.to_string_lossy()],
        )?;
        Ok(())
    }

    /// Says that entry `id`'s original is now at `path` within its disk.
    fn set_path(&self, id: i64, path: &Path) -> Result<()> {
        self.db().execute(
            "UPDATE queue SET path = ?2 WHERE id = ?1",
            params![id, path.to_string_lossy()],
        )?;
        Ok(())
    }

    fn set_work(&self, id: i64, work: Option<&Path>, staged: bool) -> Result<()> {
        self.db().execute(
            "UPDATE queue SET work = ?2, staged = ?3 WHERE id = ?1",
            params![id, work.map(|path| path.to_string_lossy()), staged],
        )?;
        Ok(())
    }

    fn set_new_size(&self, id: i64, size: u64) -> Result<()> {
        self.db().execute(
            "UPDATE queue SET new_size = ?2 WHERE id = ?1",
            params![id, size as i64],
        )?;
        Ok(())
    }

    /// Notes about how many seconds entry `id`'s encode should take.
    pub fn set_estimate(&self, id: i64, seconds: u64) -> Result<()> {
        self.db().execute(
            "UPDATE queue SET estimate = ?2 WHERE id = ?1",
            params![id, seconds as i64],
        )?;
        Ok(())
    }

    /// Notes how many seconds entry `id`'s encode took.
    fn set_took(&self, id: i64, seconds: u64) -> Result<()> {
        self.db().execute(
            "UPDATE queue SET took = ?2 WHERE id = ?1",
            params![id, seconds as i64],
        )?;
        Ok(())
    }

    /// How the encodes done lately kept to their estimates, for each
    /// encoder: over its last [`RECENT`] entries that have both, so it
    /// follows the computer as it is now. What estimates are scaled by,
    /// and what a run goes by until its own first file is done.
    pub fn paces(&self) -> HashMap<Encoder, Pace> {
        let mut paces: HashMap<Encoder, (Pace, usize)> = HashMap::new();
        let entries = self.entries().unwrap_or_default();
        for entry in entries.iter().rev() {
            let (Some(took), Some(estimate)) = (entry.took, entry.estimate) else {
                continue;
            };
            let (pace, count) = paces.entry(entry.recipe.encoder).or_default();
            if *count < RECENT {
                pace.taken += took as f64;
                pace.expected += estimate as f64;
                *count += 1;
            }
        }
        paces
            .into_iter()
            .map(|(encoder, (pace, _))| (encoder, pace))
            .collect()
    }

    /// Puts entry `id` back to waiting, with no new file.
    fn put_back(&self, id: i64, note: Option<&str>) -> Result<()> {
        self.set_work(id, None, false)?;
        self.set(id, Stage::Waiting, note)
    }

    /// Writes down that process `pid` has begun a run over `files`, and
    /// gives the run's id. Runs from long ago are let go.
    pub fn begin_run(&self, pid: u32, files: &[PathBuf]) -> Result<i64> {
        let files: Vec<String> = files
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect();
        let db = self.db();
        db.execute(
            "INSERT INTO runs (pid, started, files) VALUES (?1, ?2, ?3)",
            params![pid, now(), serde_json::to_string(&files)?],
        )?;
        let id = db.last_insert_rowid();
        db.execute(
            "DELETE FROM runs WHERE id <= ?1 AND ended IS NOT NULL",
            [id - RUNS_KEPT],
        )?;
        Ok(id)
    }

    /// Writes down how far run `id` has got.
    pub fn record(&self, id: i64, progress: &Snapshot) -> Result<()> {
        self.db().execute(
            "UPDATE runs SET progress = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(progress)?],
        )?;
        Ok(())
    }

    /// Writes down that run `id` has ended, as `progress` and `outcome`
    /// say, its files having come out `saved` bytes smaller, and the disks
    /// it left files waiting for (by [`Volume`] id) `away`.
    pub fn end_run(
        &self,
        id: i64,
        progress: &Snapshot,
        outcome: &Outcome,
        saved: u64,
        away: &[String],
    ) -> Result<()> {
        self.db().execute(
            "UPDATE runs SET ended = ?2, progress = ?3, outcome = ?4, saved = ?5, away = ?6
             WHERE id = ?1",
            params![
                id,
                now(),
                serde_json::to_string(progress)?,
                serde_json::to_string(outcome)?,
                saved as i64,
                serde_json::to_string(away)?
            ],
        )?;
        Ok(())
    }

    /// The disks (by [`Volume`] id) that unfinished files are waiting for.
    pub fn away(&self) -> Result<Vec<String>> {
        let mut away: Vec<String> = self
            .unfinished()?
            .into_iter()
            .filter(|entry| entry.location().is_none())
            .map(|entry| entry.volume)
            .collect();
        away.sort();
        away.dedup();
        Ok(away)
    }

    /// Ends every run still written down as going: what a worker that was
    /// cut off without warning (a crash, a power cut) left. Only to be
    /// called when no worker is running. Each is ended as stopped, after
    /// the files it had done.
    pub fn end_interrupted(&self) -> Result<()> {
        let runs = self.runs_where("ended IS NULL")?;
        for run in runs {
            let progress = run.progress.unwrap_or_default().interrupted();
            let done = progress
                .items
                .iter()
                .filter(|item| item.stage == job::Stage::Done)
                .count();
            let outcome = Outcome {
                done,
                failed: Vec::new(),
                cancelled: true,
            };
            log::warn!("re-encode queue: run {} was cut off", run.id);
            self.end_run(run.id, &progress, &outcome, run.saved, &[])?;
            self.db()
                .execute("UPDATE runs SET cut = 1 WHERE id = ?1", [run.id])?;
        }
        Ok(())
    }

    pub fn run(&self, id: i64) -> Result<Option<Run>> {
        Ok(self.runs_where(&format!("id = {id}"))?.pop())
    }

    /// The run begun last, if there has been one.
    pub fn latest_run(&self) -> Result<Option<Run>> {
        Ok(self.runs_where("id = (SELECT MAX(id) FROM runs)")?.pop())
    }

    /// The `count` runs begun last, the latest first.
    pub fn latest_runs(&self, count: usize) -> Result<Vec<Run>> {
        let mut runs = self.runs_where(&format!(
            "id IN (SELECT id FROM runs ORDER BY id DESC LIMIT {count})"
        ))?;
        runs.reverse();
        Ok(runs)
    }

    fn runs_where(&self, condition: &str) -> Result<Vec<Run>> {
        let db = self.db();
        let mut query = db.prepare(&format!(
            "SELECT id, pid, started, ended, files, progress, outcome, saved, pause, finish,
                    stop, seen, cut, away, ask
             FROM runs WHERE {condition} ORDER BY id"
        ))?;
        let rows = query.query_map([], read_run)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Asks run `id` to hold where it is, to end after the file in hand,
    /// and to stop, or takes that back. The worker reads it as it goes.
    pub fn ask(&self, id: i64, asked: Asked) -> Result<()> {
        self.db().execute(
            "UPDATE runs SET pause = ?2, finish = ?3, stop = ?4 WHERE id = ?1",
            params![id, asked.pause, asked.finish, asked.stop],
        )?;
        Ok(())
    }

    /// What has been asked of run `id`.
    pub fn asked(&self, id: i64) -> Result<Asked> {
        Ok(self.db().query_row(
            "SELECT pause, finish, stop FROM runs WHERE id = ?1",
            [id],
            |row| {
                Ok(Asked {
                    pause: row.get(0)?,
                    finish: row.get(1)?,
                    stop: row.get(2)?,
                })
            },
        )?)
    }

    /// Notes that the person has seen how run `id` ended.
    pub fn saw(&self, id: i64) -> Result<()> {
        self.db()
            .execute("UPDATE runs SET seen = 1 WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Asks for a worker to run through the queue, as the app does before
    /// it starts one. Gives the ask's number, for [`Queue::taken`].
    pub fn ask_for_worker(&self) -> Result<i64> {
        let db = self.db();
        db.execute("UPDATE asks SET asked = asked + 1 WHERE id = 1", [])?;
        Ok(db.query_row("SELECT asked FROM asks WHERE id = 1", [], |row| row.get(0))?)
    }

    /// The number of the latest ask, and of the latest one taken up.
    pub fn asks(&self) -> Result<(i64, i64)> {
        Ok(self
            .db()
            .query_row("SELECT asked, taken FROM asks WHERE id = 1", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?)
    }

    /// Writes down that run `id` takes up the asks up to `ask`, as the
    /// worker does once the run has begun: a worker cut off before then
    /// leaves the ask for the next.
    pub fn take_asks(&self, id: i64, ask: i64) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("UPDATE runs SET ask = ?2 WHERE id = ?1", [id, ask])?;
        tx.execute("UPDATE asks SET taken = MAX(taken, ?1) WHERE id = 1", [ask])?;
        tx.commit()?;
        Ok(())
    }

    /// Takes back the ask numbered `ask` and those before it, as the app
    /// does when the person stopped the run it followed for it: no run is
    /// to begin for them.
    pub fn withdraw(&self, ask: i64) -> Result<()> {
        self.db()
            .execute("UPDATE asks SET taken = MAX(taken, ?1) WHERE id = 1", [ask])?;
        Ok(())
    }

    /// Whether an ask is waiting for a worker to take it up.
    pub fn asks_waiting(&self) -> Result<bool> {
        Ok(self
            .db()
            .query_row("SELECT taken < asked FROM asks WHERE id = 1", [], |row| {
                row.get(0)
            })?)
    }

    /// Whether the ask numbered `ask` has been taken up by a worker.
    pub fn taken(&self, ask: i64) -> Result<bool> {
        Ok(self
            .db()
            .query_row("SELECT taken >= ?1 FROM asks WHERE id = 1", [ask], |row| {
                row.get(0)
            })?)
    }
}

/// How long one process waits for the other to finish writing.
const BUSY: Duration = Duration::from_secs(10);

/// How many runs are kept, so how the last ones ended can be shown.
const RUNS_KEPT: i64 = 20;

/// One time a worker went through the queue.
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub id: i64,
    /// The worker that ran it.
    pub pid: u32,
    /// When it began and ended, in seconds since 1970.
    pub started: i64,
    pub ended: Option<i64>,
    /// Where its files were when it began, in its order.
    pub files: Vec<PathBuf>,
    /// How far it had got when last written down.
    pub progress: Option<Snapshot>,
    /// How it ended, once it has.
    pub outcome: Option<Outcome>,
    /// Bytes its finished files came out smaller by, once it has ended.
    pub saved: u64,
    pub asked: Asked,
    /// Whether the person has seen how it ended.
    pub seen: bool,
    /// Whether its worker was cut off without warning (a crash, a power
    /// cut), so it was ended by whoever found it.
    pub cut: bool,
    /// The disks (by [`Volume`] id) it left files waiting for, or found
    /// away as it began.
    pub away: Vec<String>,
    /// The latest of the app's asks it took up ([`Queue::ask_for_worker`]).
    pub ask: i64,
}

impl Run {
    /// Whether the person stopped or paused it, so that only they take it
    /// up again.
    pub fn held_by_person(&self) -> bool {
        self.asked.pause || self.asked.finish || self.asked.stop
    }
}

/// What the app has asked of a run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Asked {
    /// Hold the encode in hand where it is.
    pub pause: bool,
    /// End once the file in hand is done.
    pub finish: bool,
    /// Stop, leaving the file in hand as it was.
    pub stop: bool,
}

fn read_run(row: &rusqlite::Row) -> rusqlite::Result<Run> {
    fn json<T: serde::de::DeserializeOwned>(text: Option<String>) -> Option<T> {
        serde_json::from_str(&text?).ok()
    }
    let files: Vec<String> = json(row.get(4)?).unwrap_or_default();
    Ok(Run {
        id: row.get(0)?,
        pid: row.get(1)?,
        started: row.get(2)?,
        ended: row.get(3)?,
        files: files.into_iter().map(PathBuf::from).collect(),
        progress: json(row.get(5)?),
        outcome: json(row.get(6)?),
        saved: row.get::<_, i64>(7)? as u64,
        asked: Asked {
            pause: row.get(8)?,
            finish: row.get(9)?,
            stop: row.get(10)?,
        },
        seen: row.get(11)?,
        cut: row.get(12)?,
        away: json(row.get(13)?).unwrap_or_default(),
        ask: row.get(14)?,
    })
}

/// Seconds since 1970.
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

fn read(row: &rusqlite::Row) -> rusqlite::Result<Entry> {
    let recipe: String = row.get(4)?;
    let recipe = serde_json::from_str(&recipe).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(Entry {
        id: row.get(0)?,
        volume: row.get(1)?,
        volume_name: row.get(2)?,
        path: PathBuf::from(row.get::<_, String>(3)?),
        recipe,
        size: row.get::<_, i64>(5)? as u64,
        modified: row.get(6)?,
        stage: Stage::named(&row.get::<_, String>(7)?),
        work: row.get::<_, Option<String>>(8)?.map(PathBuf::from),
        staged: row.get(9)?,
        new_size: row.get::<_, Option<i64>>(10)?.map(|size| size as u64),
        note: row.get(11)?,
        estimate: row.get::<_, Option<i64>>(12)?.map(|s| s as u64),
        took: row.get::<_, Option<i64>>(13)?.map(|s| s as u64),
    })
}

/// The second a file was last changed.
fn modified(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_secs() as i64)
}

/// Removes the new file an entry had so far, wherever it is.
fn discard(entry: &Entry) {
    if let Some(path) = entry.location() {
        let partial = partial_path(&path);
        // A swap cut short after the original went to the Trash: the new
        // file, checked whole, is the only one left where the original
        // was. It is put in place, and kept under its own name if it
        // can't be; never removed.
        let whole = std::fs::metadata(&partial).is_ok_and(|meta| meta.len() > 0);
        if entry.stage == Stage::Swapping && whole && !path.exists() {
            if let Err(e) = std::fs::rename(&partial, &path) {
                log::warn!(
                    "re-encode queue: could not put {} in place: {e}",
                    partial.display()
                );
            }
            return;
        }
        std::fs::remove_file(partial).ok();
    }
    if let Some(work) = &entry.work {
        std::fs::remove_file(work).ok();
    }
}

/// Where new files are written, and how much of that disk is left alone.
#[derive(Debug, Clone)]
pub struct Workplace {
    /// The working folder, on the startup disk.
    pub folder: PathBuf,
    /// Bytes of the working folder's disk that are never used.
    pub reserve: u64,
}

/// The room left free on the startup disk, whatever is being encoded.
pub const RESERVE: u64 = 10_000_000_000;

/// Room a disk must have beyond the new file's size for it to be brought
/// back: the file system's own bookkeeping.
const SLACK: u64 = 64 * 1024 * 1024;

/// The share of a file's progress that is its encode; the rest is the new
/// file being brought back.
const ENCODE_SHARE: f64 = 0.97;

/// How many of an encoder's latest timed files its pace goes by.
pub const RECENT: usize = 20;

/// Time taken against time expected, in seconds, over encodes that are
/// done: how far off the estimates run on this computer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pace {
    pub taken: f64,
    pub expected: f64,
}

impl Pace {
    /// What an estimate is multiplied by to come out as the encodes have
    /// been taking: `None` with nothing to go by. Kept within ten times
    /// either way, so one odd file cannot throw every estimate off.
    pub fn ratio(&self) -> Option<f64> {
        (self.expected > 0.).then(|| (self.taken / self.expected).clamp(0.1, 10.))
    }
}

/// About how long a run has left, from its items as `run` reports them:
/// each file still to do, and what is left of the one in hand, at its
/// estimate scaled by how the files this run has done kept to theirs
/// (by `before`, from earlier runs, until one is done). A file with no
/// estimate counts as a typical one. With `in_hand_only`, only the file in
/// hand is left (the run ends after it). `None` with nothing to go by.
pub fn time_left(items: &[ItemStatus], before: Pace, in_hand_only: bool) -> Option<Duration> {
    let secs = |d: Duration| d.as_secs_f64();
    let now = items
        .iter()
        .filter(|item| item.stage == job::Stage::Done)
        .filter_map(|item| Some((secs(item.took?), secs(item.expected?))))
        .fold(Pace::default(), |pace, (taken, expected)| Pace {
            taken: pace.taken + taken,
            expected: pace.expected + expected,
        });
    let pace = if now.expected > 0. { now } else { before };
    let ratio = pace.ratio().unwrap_or(1.);
    let mean = |values: Vec<f64>| {
        (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
    };
    let typical = mean(
        items
            .iter()
            .filter_map(|item| Some(secs(item.expected?) * ratio))
            .collect(),
    )
    .or_else(|| {
        mean(
            items
                .iter()
                .filter_map(|item| Some(secs(item.took?)))
                .collect(),
        )
    })?;
    let left: f64 = items
        .iter()
        .filter_map(|item| {
            let share = match item.stage {
                job::Stage::Active => match item.bytes_total {
                    0 => 1.,
                    total => 1. - item.bytes_done.min(total) as f64 / total as f64,
                },
                job::Stage::Waiting if !in_hand_only => 1.,
                _ => return None,
            };
            let whole = item.expected.map_or(typical, |e| secs(e) * ratio);
            Some(whole * share)
        })
        .sum();
    Some(Duration::from_secs_f64(left))
}

/// What the person can ask of a run besides stopping it.
#[derive(Default)]
pub struct Controls {
    /// Holds the encode in hand where it is, until cleared.
    pub pause: AtomicBool,
    /// Ends the run once the file in hand is done.
    pub finish_current: AtomicBool,
}

/// How one file's turn ended.
enum End {
    /// In place. `encoded` when the encode itself ran in this turn, rather
    /// than in an earlier run this one took up.
    Done { encoded: bool },
    /// Left as it was, with the reason.
    Skipped(String),
    /// Kept for the next run, with what it waits for.
    Held(String),
    /// The run was stopped; the file is as it was.
    Stopped,
}

/// Works through every unfinished entry in turn, as one job: an item per
/// file on `progress`, measured in the bytes of each original. Entries a
/// previous run left part-way are picked up where they stood. An entry
/// whose disk is away, or whose disk has no room for the new file, is
/// kept, with the reason as its note and among the outcome's failures;
/// run again when that has changed. Once `progress` is stopped, the file
/// in hand is left as it was and the rest are not begun.
pub fn run(
    queue: &Queue,
    workplace: &Workplace,
    progress: &Progress,
    controls: &Controls,
) -> Outcome {
    let mut outcome = Outcome::default();
    let entries = match queue.unfinished() {
        Ok(entries) => entries,
        Err(e) => {
            outcome
                .failed
                .push(("The queue".to_owned(), job::reason(&e)));
            return outcome;
        }
    };
    sweep(&workplace.folder, &entries);
    let paths: Vec<PathBuf> = entries
        .iter()
        .map(|entry| entry.location().unwrap_or_else(|| entry.path.clone()))
        .collect();
    progress.list(&paths);
    for (index, entry) in entries.iter().enumerate() {
        progress.size(index, entry.size, 1);
        progress.expect(index, entry.estimate.map(Duration::from_secs));
    }

    for (index, entry) in entries.iter().enumerate() {
        if progress.cancelled() {
            outcome.cancelled = true;
            break;
        }
        if controls.finish_current.load(Ordering::Relaxed) && index > 0 {
            break;
        }
        let name = entry.name();
        progress.stage(index, job::Stage::Active);
        progress.begin_file(&name);
        // Bytes counted so far for this file, so its share is counted once.
        let mut counted = 0u64;
        let size = entry.size;
        let mut report = |fraction: f64| {
            let now = (fraction.clamp(0., 1.) * size as f64) as u64;
            if now > counted {
                progress.add(now - counted);
                counted = now;
            }
        };
        // How long the file took, less the time it was held paused.
        let began = Instant::now();
        let mut held = Duration::ZERO;
        let result = advance(
            queue,
            entry,
            index,
            workplace,
            progress,
            controls,
            &mut held,
            &mut report,
        );
        if matches!(result, Ok(End::Stopped)) {
            progress.stage(index, job::Stage::Waiting);
            outcome.cancelled = true;
            break;
        }
        // Done or not, the file has been dealt with: the bar moves on.
        progress.add(size.saturating_sub(counted));
        progress.end_files(1);
        let ended = match result {
            Ok(End::Done { encoded }) => {
                let took = encoded.then(|| began.elapsed().saturating_sub(held));
                if let Some(took) = took
                    && let Err(e) = queue.set_took(entry.id, took.as_secs())
                {
                    log::warn!("re-encode queue: “{name}”: {e:#}");
                }
                let after = queue
                    .entry(entry.id)
                    .ok()
                    .flatten()
                    .and_then(|e| e.new_size);
                progress.result(index, took, after);
                progress.stage(index, job::Stage::Done);
                outcome.done += 1;
                Ok(())
            }
            Ok(End::Skipped(why)) => {
                progress.stage(index, job::Stage::Skipped);
                queue.set(entry.id, Stage::Skipped, Some(&why))
            }
            Ok(End::Held(why)) => {
                progress.stage(index, job::Stage::Failed(why.clone()));
                outcome.failed.push((name.clone(), why));
                Ok(())
            }
            Ok(End::Stopped) => Ok(()),
            Err(e) => {
                // Whatever was written goes; the original is as it was.
                if let Ok(Some(now)) = queue.entry(entry.id) {
                    discard(&now);
                }
                let reason = job::reason(&e);
                outcome.fail(progress, index, name.clone(), &e);
                queue
                    .set_work(entry.id, None, false)
                    .and_then(|()| queue.set(entry.id, Stage::Failed, Some(&reason)))
            }
        };
        if let Err(e) = ended {
            log::warn!("re-encode queue: “{name}”: {e:#}");
        }
    }
    outcome
}

/// Takes one entry, the item at `index` of `progress`, as far as it will
/// go.
#[allow(clippy::too_many_arguments)]
fn advance(
    queue: &Queue,
    entry: &Entry,
    index: usize,
    workplace: &Workplace,
    progress: &Progress,
    controls: &Controls,
    held: &mut Duration,
    report: &mut (dyn FnMut(f64) + Send),
) -> Result<End> {
    let away = || End::Held(format!("Waiting for “{}”", entry.volume_name));
    let Some(volume) = Volume::mounted(&entry.volume) else {
        return Ok(away());
    };
    let id = entry.id;
    let cancel = progress.stop_flag();
    // Where the original is now: where it was queued, or wherever it was
    // renamed or moved to since. The entry and the run are told.
    let follow = |entry: &Entry| -> Result<PathBuf> {
        let queued = volume.mount.join(&entry.path);
        let found = locate(&queued, entry.size, entry.modified, &volume.mount);
        if found != queued {
            queue.set_path(id, &volume.relative(&found)?)?;
            progress.moved(index, &found);
            log::info!(
                "re-encode queue: “{}” was renamed or moved; following it to “{}”",
                queued.display(),
                found.display()
            );
        }
        Ok(found)
    };
    // Mid-swap the original may already be in the Trash: it is where it
    // was, and recovery finishes from what is there.
    let mut path = match entry.stage {
        Stage::Swapping => volume.mount.join(&entry.path),
        _ => follow(entry)?,
    };
    let mut partial = partial_path(&path);

    let mut stage = recover(queue, entry, &path)?;
    if stage == Stage::Done {
        return Ok(End::Done { encoded: false });
    }
    let encoded = stage == Stage::Waiting;
    // As recovery left it.
    let mut entry = queue.entry(id)?.context("the entry is gone")?;

    if stage == Stage::Waiting {
        let meta = std::fs::metadata(&path)?;
        if meta.len() != entry.size || modified(&meta) != entry.modified {
            bail!("It has changed since it was queued");
        }
        let folder = path.parent().unwrap_or(Path::new("/"));
        std::fs::create_dir_all(&workplace.folder).ok();
        // The new file is never larger than the original, so room for the
        // original is room enough.
        let staged = volume::free(&workplace.folder)
            .is_ok_and(|free| free >= entry.size.saturating_add(workplace.reserve));
        let work = match staged {
            true => staged_path(&workplace.folder, id, &path),
            false => {
                volume::require(folder, entry.size)?;
                partial.clone()
            }
        };
        queue.set_work(id, Some(&work), staged)?;
        queue.set(id, Stage::Encoding, None)?;
        // Hours of work on every core: on a thread of its own, lowered,
        // so the encode gives way to whatever else the computer is doing.
        let encoded = priority::run_low(|| {
            transcode::encode(&path, &work, &entry.recipe, cancel, |fraction| {
                report(f64::from(fraction) * ENCODE_SHARE);
                if controls.pause.load(Ordering::Relaxed) {
                    let paused = Instant::now();
                    while controls.pause.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed)
                    {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    *held += paused.elapsed();
                }
            })
        });
        match encoded {
            Ok(()) => {}
            Err(e) if e.is::<Cancelled>() => {
                queue.put_back(id, None)?;
                return Ok(End::Stopped);
            }
            Err(e) if e.is::<NotSmaller>() => {
                queue.set_work(id, None, false)?;
                return Ok(End::Skipped("Not smaller, left as it was".to_owned()));
            }
            // The disk went away under the encode: begin again when it is back.
            Err(_) if Volume::mounted(&entry.volume).is_none() => {
                std::fs::remove_file(&work).ok();
                let held = away();
                if let End::Held(why) = &held {
                    queue.put_back(id, Some(why))?;
                }
                return Ok(held);
            }
            Err(e) => return Err(e),
        }
        let original = crate::probe::probe(&path)?;
        transcode::verify(&original, &work, &entry.recipe)?;
        // On the disk itself, not only handed to it, before it is relied on.
        std::fs::File::open(&work)?.sync_all()?;
        queue.set_new_size(id, std::fs::metadata(&work)?.len())?;
        queue.set(id, Stage::Encoded, None)?;
        stage = Stage::Encoded;
        entry = queue.entry(id)?.context("the entry is gone")?;
    }

    if stage == Stage::Encoded {
        // It may have been renamed or moved while it was encoded.
        path = follow(&entry)?;
        partial = partial_path(&path);
        let work = entry.work.clone().context("the new file was not kept")?;
        if !entry.staged && work != partial {
            // Written beside the original before it moved: taken along.
            std::fs::rename(&work, &partial).context("could not move the new file")?;
            queue.set_work(id, Some(&partial), false)?;
        }
        if entry.staged {
            let new_size = std::fs::metadata(&work)?.len();
            let folder = path.parent().unwrap_or(Path::new("/"));
            if volume::free(folder)? < new_size.saturating_add(SLACK) {
                let why = format!(
                    "Not enough room on {}. Empty its Trash to carry on.",
                    volume.called()
                );
                queue.set(id, Stage::Encoded, Some(&why))?;
                return Ok(End::Held(why));
            }
            queue.set(id, Stage::CopyingBack, None)?;
            let brought = bring(&work, &partial, cancel, |fraction| {
                report(ENCODE_SHARE + fraction * (1. - ENCODE_SHARE));
            });
            match brought {
                Ok(()) => {}
                Err(e) => {
                    // The new file is still whole in the working folder.
                    std::fs::remove_file(&partial).ok();
                    if e.is::<Cancelled>() {
                        queue.set(id, Stage::Encoded, None)?;
                        return Ok(End::Stopped);
                    }
                    if Volume::mounted(&entry.volume).is_none() {
                        let held = away();
                        if let End::Held(why) = &held {
                            queue.set(id, Stage::Encoded, Some(why))?;
                        }
                        return Ok(held);
                    }
                    return Err(e);
                }
            }
        }
        // From here the new file is the one beside the original.
        queue.set_work(id, Some(&partial), false)?;
        queue.set(id, Stage::Swapping, None)?;
    }

    crate::fs::trash(std::slice::from_ref(&path))
        .context("could not move the original to the Trash")?;
    if let Err(e) = std::fs::rename(&partial, &path) {
        // The original is in the Trash and the new file is whole beside
        // where it was: kept as it stands, for the next run to finish.
        let why = format!("Could not put the new file in place: {e}");
        queue.set(id, Stage::Swapping, Some(&why))?;
        return Ok(End::Held(why));
    }
    finish(queue, id, &path)?;
    Ok(End::Done { encoded })
}

/// Where the original queued at `queued`, `size` bytes long and last
/// changed at second `modified`, is now: `queued` while anything is there
/// (a file that has changed is left for the caller to refuse, not swapped
/// for a copy that looks like it); otherwise the file of that size and age
/// in its folder, in the folder
/// that holds its folder, or in another folder there (renamed, its folder
/// renamed, or moved beside). A file's size to the byte and the second it
/// was last changed are kept by a rename and tell one video from another;
/// a file ID would not do, since it isn't kept on every disk (exFAT).
/// `queued` when it is nowhere near, for the caller to find it missing or
/// changed. Never looks above `mount`.
fn locate(queued: &Path, size: u64, modified_at: i64, mount: &Path) -> PathBuf {
    let it = |path: &Path| {
        std::fs::metadata(path).is_ok_and(|meta| {
            meta.is_file() && meta.len() == size && modified(&meta) == modified_at
        })
    };
    if std::fs::symlink_metadata(queued).is_ok() {
        return queued.to_owned();
    }
    let folder = queued.parent();
    let mut places: Vec<PathBuf> = folder.into_iter().map(Path::to_owned).collect();
    // Not beside folders of the home folder or a disk's top: those are
    // Desktop, Documents and Downloads, which the system asks before
    // letting anything look into, or a whole disk's worth.
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(above) = folder.and_then(Path::parent).filter(|above| {
        above.starts_with(mount) && *above != mount && Some(*above) != home.as_deref()
    }) {
        places.push(above.to_owned());
        if let Ok(listing) = std::fs::read_dir(above) {
            let mut beside: Vec<PathBuf> = listing
                .flatten()
                .filter(|item| item.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|item| item.path())
                .filter(|place| Some(place.as_path()) != folder)
                .collect();
            beside.sort();
            places.extend(beside);
        }
    }
    for place in places {
        let Ok(listing) = std::fs::read_dir(&place) else {
            continue;
        };
        let mut files: Vec<PathBuf> = listing.flatten().map(|item| item.path()).collect();
        files.sort();
        if let Some(found) = files.into_iter().find(|file| it(file)) {
            return found;
        }
    }
    queued.to_owned()
}

fn finish(queue: &Queue, id: i64, path: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::metadata(path) {
        queue.set_new_size(id, meta.len())?;
    }
    queue.set_work(id, None, false)?;
    queue.set(id, Stage::Done, None)
}

/// Works out where an entry a previous run left part-way really stands,
/// from the files that are there, clears away what can't be used, and
/// writes the stage down: waiting, encoded, swapping or done.
fn recover(queue: &Queue, entry: &Entry, path: &Path) -> Result<Stage> {
    let id = entry.id;
    let partial = partial_path(path);
    let whole = |file: &Path| std::fs::metadata(file).is_ok_and(|meta| meta.len() > 0);
    match entry.stage {
        Stage::Waiting | Stage::Encoding => {
            // Whatever an encode cut short wrote is not a file to keep.
            if let Some(work) = &entry.work {
                std::fs::remove_file(work).ok();
            }
            queue.put_back(id, None)?;
            Ok(Stage::Waiting)
        }
        Stage::Encoded | Stage::CopyingBack => {
            // A copy cut short is made again from the working folder.
            if entry.staged {
                std::fs::remove_file(&partial).ok();
            }
            let kept = entry.work.as_deref().is_some_and(whole);
            if kept {
                queue.set(id, Stage::Encoded, None)?;
                Ok(Stage::Encoded)
            } else {
                queue.put_back(id, None)?;
                Ok(Stage::Waiting)
            }
        }
        Stage::Swapping => match (path.exists(), whole(&partial)) {
            // Both are there: the swap had not begun.
            (true, true) => Ok(Stage::Swapping),
            // The original is in the Trash and the new file is not yet
            // named: finish.
            (false, true) => {
                std::fs::rename(&partial, path).context("could not put the new file in place")?;
                finish(queue, id, path)?;
                Ok(Stage::Done)
            }
            // Only one file, under the original's name: the new one if it
            // is the size the new one was, otherwise the original.
            (true, false) => {
                let size = std::fs::metadata(path)?.len();
                if entry.new_size == Some(size) && size != entry.size {
                    finish(queue, id, path)?;
                    Ok(Stage::Done)
                } else {
                    queue.put_back(id, None)?;
                    Ok(Stage::Waiting)
                }
            }
            (false, false) => bail!("Neither the original nor the new file is there"),
        },
        Stage::Done | Stage::Skipped | Stage::Failed => Ok(entry.stage),
    }
}

/// Where entry `id`'s new file is written in the working folder: named
/// for the entry, with the original's extension so that it is written in
/// the same container.
fn staged_path(folder: &Path, id: i64, original: &Path) -> PathBuf {
    let mut name = id.to_string();
    if let Some(extension) = original.extension() {
        name = format!("{name}.{}", extension.to_string_lossy());
    }
    folder.join(name)
}

/// Removes from the working folder every file that no unfinished entry
/// is keeping there: what a crash or a forgotten entry left behind.
fn sweep(folder: &Path, entries: &[Entry]) {
    let Ok(listing) = std::fs::read_dir(folder) else {
        return;
    };
    for file in listing.flatten() {
        let path = file.path();
        let ours = path
            .file_stem()
            .is_some_and(|stem| stem.to_string_lossy().parse::<i64>().is_ok());
        let kept = entries
            .iter()
            .any(|entry| entry.work.as_deref() == Some(path.as_path()));
        if ours && !kept {
            std::fs::remove_file(&path).ok();
        }
    }
}

/// Brings the whole new file at `from` to `to`, and removes `from`: a
/// rename when both are on one disk, a copy otherwise. Either way `to` is
/// on its disk, not only handed to it, when this returns.
fn bring(from: &Path, to: &Path, cancel: &AtomicBool, progress: impl FnMut(f64)) -> Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    copy(from, to, cancel, progress)?;
    std::fs::remove_file(from).ok();
    Ok(())
}

/// Bytes read and written at a time.
const CHUNK: usize = 4 * 1024 * 1024;

/// Copies `from` to `to`, which must not exist, and sees it onto the disk.
/// A copy that is stopped, fails or comes out the wrong size is an error;
/// what was written is left for the caller to remove.
fn copy(from: &Path, to: &Path, cancel: &AtomicBool, mut progress: impl FnMut(f64)) -> Result<()> {
    let mut source = std::fs::File::open(from)?;
    let total = source.metadata()?.len();
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let mut buffer = vec![0u8; CHUNK];
    let mut done = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!(Cancelled);
        }
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        target.write_all(&buffer[..read])?;
        done += read as u64;
        if total > 0 {
            progress(done as f64 / total as f64);
        }
    }
    target.sync_all()?;
    if done != total || target.metadata()?.len() != total {
        bail!("The copy came out a different size");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Rule;
    use crate::transcode::{Encoder, Quality};

    const RECIPE: Recipe = Recipe {
        stream: 0,
        width: 320,
        height: 180,
        encoder: Encoder::Fast,
        quality: Quality::Balanced,
        audio: Rule::Keep,
    };

    /// A folder with an "original" in it, the queue with that file in it,
    /// and a working folder. The files are not media: nothing here encodes.
    struct Fixture {
        _dir: tempfile::TempDir,
        queue: Queue,
        original: PathBuf,
        workplace: Workplace,
        entry: Entry,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // A folder down, so that looking beside it for a file renamed
        // stays within this test's own folder.
        let films = root.join("Films");
        std::fs::create_dir(&films).unwrap();
        let original = films.join("Film (2019).mkv");
        std::fs::write(&original, vec![b'o'; 4000]).unwrap();
        let folder = root.join("work");
        std::fs::create_dir(&folder).unwrap();
        let queue = Queue::in_memory().unwrap();
        let entry = queue.add(&original, &RECIPE).unwrap();
        Fixture {
            _dir: dir,
            queue,
            original,
            workplace: Workplace { folder, reserve: 0 },
            entry,
        }
    }

    impl Fixture {
        /// Leaves the entry as a run that died at `stage` would have, with
        /// its new file (if any) at `work`.
        fn left_at(&self, stage: Stage, work: Option<&Path>, staged: bool) {
            self.queue.set_work(self.entry.id, work, staged).unwrap();
            self.queue.set(self.entry.id, stage, None).unwrap();
        }

        fn now(&self) -> Entry {
            self.queue.entry(self.entry.id).unwrap().unwrap()
        }

        fn run(&self) -> Outcome {
            run(
                &self.queue,
                &self.workplace,
                &Progress::default(),
                &Controls::default(),
            )
        }

        fn staged(&self) -> PathBuf {
            staged_path(&self.workplace.folder, self.entry.id, &self.original)
        }

        fn partial(&self) -> PathBuf {
            partial_path(&self.original)
        }
    }

    #[test]
    fn a_renamed_or_moved_original_is_found_again() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let films = root.join("2014");
        let folder = films.join("Anjaan (2014)");
        std::fs::create_dir_all(&folder).unwrap();
        let queued = folder.join("Anjaan (2014).mkv");
        std::fs::write(&queued, vec![b'a'; 4000]).unwrap();
        let meta = std::fs::metadata(&queued).unwrap();
        let (size, at) = (meta.len(), modified(&meta));
        let find = || locate(&queued, size, at, &root);
        assert_eq!(find(), queued);
        // Renamed in its folder.
        let renamed = folder.join("Anjaan.mkv");
        std::fs::rename(&queued, &renamed).unwrap();
        assert_eq!(find(), renamed);
        // Its folder renamed too.
        let new_folder = films.join("Anjaan");
        std::fs::rename(&folder, &new_folder).unwrap();
        assert_eq!(find(), new_folder.join("Anjaan.mkv"));
        // A file where it was is taken to be it, changed: never swapped
        // for a look-alike elsewhere.
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&queued, vec![b'b'; 10]).unwrap();
        assert_eq!(find(), queued);
        std::fs::remove_file(&queued).unwrap();
        // Gone altogether: where it was queued, for the caller to find
        // changed or missing.
        std::fs::remove_file(new_folder.join("Anjaan.mkv")).unwrap();
        assert_eq!(find(), queued);
    }

    #[test]
    fn a_file_renamed_while_it_was_encoded_is_swapped_in_under_its_new_name() {
        let f = fixture();
        let work = f.staged();
        std::fs::write(&work, "new film").unwrap();
        f.left_at(Stage::Encoded, Some(&work), true);
        let renamed = f.original.with_file_name("Film.mkv");
        std::fs::rename(&f.original, &renamed).unwrap();
        let progress = Progress::default();
        let outcome = run(&f.queue, &f.workplace, &progress, &Controls::default());
        assert_eq!(outcome.done, 1, "{outcome:?}");
        assert_eq!(std::fs::read(&renamed).unwrap(), b"new film");
        assert!(!f.original.exists());
        assert_eq!(f.now().location().as_deref(), Some(renamed.as_path()));
        let item = &progress.items(0, 1)[0];
        assert_eq!(item.moved_to.as_deref(), Some(renamed.as_path()));
        assert_eq!(item.name, "Film.mkv");
    }

    #[test]
    fn a_file_renamed_after_it_was_encoded_beside_itself_takes_the_new_file_along() {
        let f = fixture();
        let work = f.partial();
        std::fs::write(&work, "new film").unwrap();
        f.left_at(Stage::Encoded, Some(&work), false);
        let renamed = f.original.with_file_name("Film.mkv");
        std::fs::rename(&f.original, &renamed).unwrap();
        let outcome = f.run();
        assert_eq!(outcome.done, 1, "{outcome:?}");
        assert_eq!(std::fs::read(&renamed).unwrap(), b"new film");
        assert!(!work.exists());
    }

    #[test]
    fn a_file_the_app_renamed_is_where_it_was_renamed_to() {
        let f = fixture();
        let renamed = f.original.with_file_name("Film.mkv");
        std::fs::rename(&f.original, &renamed).unwrap();
        f.queue.moved(&f.original, &renamed).unwrap();
        assert_eq!(f.now().location().as_deref(), Some(renamed.as_path()));
        // An entry that has ended is history, and keeps its path.
        f.queue.set(f.entry.id, Stage::Done, None).unwrap();
        let back = f.original.clone();
        std::fs::rename(&renamed, &back).unwrap();
        f.queue.moved(&renamed, &back).unwrap();
        assert_eq!(f.now().location().as_deref(), Some(renamed.as_path()));
    }

    #[test]
    fn a_file_is_queued_once_and_remembered_by_its_disk() {
        let f = fixture();
        assert_eq!(f.entry.stage, Stage::Waiting);
        assert_eq!(f.entry.size, 4000);
        assert_eq!(f.entry.recipe, RECIPE);
        assert_eq!(f.entry.location().as_deref(), Some(f.original.as_path()));
        assert_eq!(f.entry.name(), "Film (2019).mkv");
        // Queued again while it waits, it keeps its entry.
        let again = f.queue.add(&f.original, &RECIPE).unwrap();
        assert_eq!(again.id, f.entry.id);
        assert_eq!(f.queue.entries().unwrap().len(), 1);
        // Once ended it can be queued afresh.
        f.queue.set(f.entry.id, Stage::Failed, Some("x")).unwrap();
        assert!(f.queue.unfinished().unwrap().is_empty());
        assert_ne!(f.queue.add(&f.original, &RECIPE).unwrap().id, f.entry.id);
        f.queue.clear_ended().unwrap();
        assert_eq!(f.queue.entries().unwrap().len(), 1);
    }

    #[test]
    fn the_queue_outlasts_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("queue.sqlite");
        let original = dir.path().join("film.mkv");
        std::fs::write(&original, "film").unwrap();
        let id = {
            let queue = Queue::open(&file).unwrap();
            let entry = queue.add(&original, &RECIPE).unwrap();
            queue.set(entry.id, Stage::Encoded, None).unwrap();
            entry.id
        };
        let queue = Queue::open(&file).unwrap();
        let entry = queue.entry(id).unwrap().unwrap();
        assert_eq!(entry.stage, Stage::Encoded);
        assert_eq!(entry.recipe, RECIPE);
    }

    #[test]
    fn an_encode_cut_short_is_cleared_away_and_begun_again() {
        let f = fixture();
        let work = f.staged();
        std::fs::write(&work, "half a film").unwrap();
        f.left_at(Stage::Encoding, Some(&work), true);
        let stage = recover(&f.queue, &f.now(), &f.original).unwrap();
        assert_eq!(stage, Stage::Waiting);
        assert!(!work.exists());
        assert_eq!(f.now().work, None);
        assert_eq!(std::fs::read(&f.original).unwrap().len(), 4000);
    }

    #[test]
    fn a_finished_encode_is_brought_back_without_being_encoded_again() {
        let f = fixture();
        let work = f.staged();
        std::fs::write(&work, "the new film").unwrap();
        f.left_at(Stage::Encoded, Some(&work), true);
        let outcome = f.run();
        assert_eq!(outcome.done, 1, "{:?}", outcome.failed);
        assert_eq!(std::fs::read(&f.original).unwrap(), b"the new film");
        assert!(!work.exists());
        assert!(!f.partial().exists());
        let entry = f.now();
        assert_eq!(entry.stage, Stage::Done);
        assert_eq!(entry.new_size, Some(12));
        assert_eq!(entry.work, None);
    }

    #[test]
    fn a_copy_back_cut_short_is_made_again() {
        let f = fixture();
        let work = f.staged();
        std::fs::write(&work, "the new film").unwrap();
        std::fs::write(f.partial(), "the new").unwrap();
        f.left_at(Stage::CopyingBack, Some(&work), true);
        assert_eq!(f.run().done, 1);
        assert_eq!(std::fs::read(&f.original).unwrap(), b"the new film");
        assert!(!f.partial().exists());
    }

    #[test]
    fn a_copy_back_with_nothing_to_copy_begins_again() {
        let f = fixture();
        std::fs::write(f.partial(), "the new").unwrap();
        f.left_at(Stage::CopyingBack, Some(&f.staged()), true);
        let stage = recover(&f.queue, &f.now(), &f.original).unwrap();
        assert_eq!(stage, Stage::Waiting);
        assert!(!f.partial().exists());
    }

    #[test]
    fn a_swap_cut_short_is_finished_from_whichever_file_is_there() {
        // Before the original was moved: both files are there.
        let f = fixture();
        std::fs::write(f.partial(), "the new film").unwrap();
        f.left_at(Stage::Swapping, Some(&f.partial()), false);
        assert_eq!(f.run().done, 1);
        assert_eq!(std::fs::read(&f.original).unwrap(), b"the new film");

        // After the original went to the Trash, before the rename.
        let f = fixture();
        std::fs::write(f.partial(), "the new film").unwrap();
        std::fs::remove_file(&f.original).unwrap();
        f.left_at(Stage::Swapping, Some(&f.partial()), false);
        assert_eq!(f.run().done, 1);
        assert_eq!(std::fs::read(&f.original).unwrap(), b"the new film");
        assert_eq!(f.now().stage, Stage::Done);

        // After the rename, before it was written down.
        let f = fixture();
        std::fs::write(&f.original, "the new film").unwrap();
        f.queue.set_new_size(f.entry.id, 12).unwrap();
        f.left_at(Stage::Swapping, Some(&f.partial()), false);
        assert_eq!(f.run().done, 1);
        assert_eq!(f.now().stage, Stage::Done);

        // Both gone: said, not guessed at.
        let f = fixture();
        std::fs::remove_file(&f.original).unwrap();
        f.left_at(Stage::Swapping, Some(&f.partial()), false);
        let outcome = f.run();
        assert_eq!(outcome.done, 0);
        assert!(outcome.failed[0].1.contains("Neither"), "{outcome:?}");
        assert_eq!(f.now().stage, Stage::Failed);
    }

    #[test]
    fn forgetting_a_swap_cut_short_puts_the_new_file_in_place() {
        // The original is in the Trash: the new file is the only one
        // left where it was, so it is put there, not removed.
        let f = fixture();
        std::fs::write(f.partial(), "the new film").unwrap();
        std::fs::remove_file(&f.original).unwrap();
        f.left_at(Stage::Swapping, Some(&f.partial()), false);
        f.queue.forget(f.entry.id).unwrap();
        assert_eq!(std::fs::read(&f.original).unwrap(), b"the new film");
        assert!(!f.partial().exists());
        assert!(f.queue.entry(f.entry.id).unwrap().is_none());

        // The swap had not begun: the original stays and the new file goes.
        let f = fixture();
        std::fs::write(f.partial(), "the new film").unwrap();
        f.left_at(Stage::Swapping, Some(&f.partial()), false);
        f.queue.forget(f.entry.id).unwrap();
        assert_eq!(std::fs::read(&f.original).unwrap().len(), 4000);
        assert!(!f.partial().exists());

        // An encode cut short is never put in place, original or not.
        let f = fixture();
        std::fs::write(f.partial(), "half a film").unwrap();
        std::fs::remove_file(&f.original).unwrap();
        f.left_at(Stage::Encoding, Some(&f.partial()), false);
        f.queue.forget(f.entry.id).unwrap();
        assert!(!f.original.exists());
        assert!(!f.partial().exists());
    }

    #[test]
    fn a_file_whose_disk_is_away_waits_and_keeps_its_place() {
        let f = fixture();
        f.queue
            .db()
            .execute(
                "UPDATE queue SET volume = 'unplugged', volume_name = 'Backup'",
                [],
            )
            .unwrap();
        let outcome = f.run();
        assert_eq!(outcome.done, 0);
        assert_eq!(outcome.failed[0].1, "Waiting for “Backup”");
        let entry = f.now();
        assert_eq!(entry.stage, Stage::Waiting);
        assert_eq!(entry.location(), None);
        assert_eq!(std::fs::read(&f.original).unwrap().len(), 4000);
    }

    #[test]
    fn a_file_changed_since_it_was_queued_is_left_alone() {
        let f = fixture();
        std::fs::write(&f.original, "something else now").unwrap();
        let outcome = f.run();
        assert!(outcome.failed[0].1.contains("changed"), "{outcome:?}");
        assert_eq!(f.now().stage, Stage::Failed);
        assert_eq!(std::fs::read(&f.original).unwrap(), b"something else now");
    }

    #[test]
    fn a_stopped_run_begins_nothing() {
        let f = fixture();
        let progress = Progress::default();
        progress.cancel();
        let outcome = run(&f.queue, &f.workplace, &progress, &Controls::default());
        assert!(outcome.cancelled);
        assert_eq!(f.now().stage, Stage::Waiting);
    }

    #[test]
    fn the_working_folder_keeps_only_what_the_queue_is_keeping() {
        let f = fixture();
        let kept = f.staged();
        let orphan = f.workplace.folder.join("9999.mkv");
        let stranger = f.workplace.folder.join("notes.txt");
        for file in [&kept, &orphan, &stranger] {
            std::fs::write(file, "x").unwrap();
        }
        f.left_at(Stage::Encoded, Some(&kept), true);
        sweep(&f.workplace.folder, &f.queue.unfinished().unwrap());
        assert!(kept.exists());
        assert!(!orphan.exists());
        assert!(stranger.exists(), "not ours to remove");
        // Forgetting an entry takes its new file with it.
        f.queue.forget(f.entry.id).unwrap();
        assert!(!kept.exists());
        assert!(f.original.exists());
    }

    #[test]
    fn a_copy_arrives_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        let data: Vec<u8> = (0..CHUNK + 1234).map(|i| i as u8).collect();
        std::fs::write(&from, &data).unwrap();
        let mut last = 0.;
        copy(&from, &to, &AtomicBool::new(false), |fraction| {
            last = fraction
        })
        .unwrap();
        assert_eq!(last, 1.);
        assert_eq!(std::fs::read(&to).unwrap(), data);
        // Nothing is written over.
        assert!(copy(&from, &to, &AtomicBool::new(false), |_| {}).is_err());
        std::fs::remove_file(&to).unwrap();
        let err = copy(&from, &to, &AtomicBool::new(true), |_| {}).unwrap_err();
        assert!(err.is::<Cancelled>());
    }

    fn item(stage: job::Stage, expected: Option<u64>, took: Option<u64>) -> ItemStatus {
        ItemStatus {
            name: String::new(),
            bytes_done: 0,
            bytes_total: 100,
            files: 1,
            stage,
            expected: expected.map(Duration::from_secs),
            took: took.map(Duration::from_secs),
            moved_to: None,
            bytes_after: None,
        }
    }

    #[test]
    fn time_left_starts_from_the_estimates_and_follows_the_files_done() {
        use job::Stage::{Active, Done, Failed, Skipped, Waiting};
        let left = |items: &[ItemStatus], before: Pace, in_hand_only: bool| {
            time_left(items, before, in_hand_only).map(|left| left.as_secs())
        };
        let mut items = vec![
            item(Active, Some(600), None),
            item(Waiting, Some(600), None),
            item(Waiting, Some(1200), None),
        ];
        // Nothing done yet: the estimates as they are.
        assert_eq!(left(&items, Pace::default(), false), Some(2400));
        // Halfway through the file in hand.
        items[0].bytes_done = 50;
        assert_eq!(left(&items, Pace::default(), false), Some(2100));
        // Earlier runs went twice as fast as estimated.
        let before = Pace {
            taken: 300.,
            expected: 600.,
        };
        assert_eq!(left(&items, before, false), Some(1050));
        // The first file done took half its estimate: the rest are halved,
        // whatever earlier runs did.
        items[0] = item(Done, Some(600), Some(300));
        items[1].stage = Active;
        let slower = Pace {
            taken: 600.,
            expected: 300.,
        };
        assert_eq!(left(&items, slower, false), Some(900));
        // Ending after the file in hand.
        assert_eq!(left(&items, slower, true), Some(300));
        // Skipped and held files are not to do; a file with no estimate
        // counts as a typical one: the mean estimate, 720 s, halved.
        items.push(item(Skipped, Some(600), None));
        items.push(item(Failed("Waiting for “Backup”".into()), Some(600), None));
        items.push(item(Waiting, None, None));
        assert_eq!(left(&items, slower, false), Some(900 + 360));
    }

    #[test]
    fn time_left_without_estimates_goes_by_the_files_done() {
        use job::Stage::{Done, Waiting};
        let items = [
            item(Done, None, Some(300)),
            item(Waiting, None, None),
            item(Waiting, None, None),
        ];
        let left = time_left(&items, Pace::default(), false);
        assert_eq!(left.map(|left| left.as_secs()), Some(600));
        let nothing = [item(Waiting, None, None)];
        assert_eq!(time_left(&nothing, Pace::default(), false), None);
    }

    #[test]
    fn a_queue_from_before_timing_gains_its_columns_and_keeps_its_entries() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE queue (
                 id          INTEGER PRIMARY KEY AUTOINCREMENT,
                 volume      TEXT NOT NULL,
                 volume_name TEXT NOT NULL,
                 path        TEXT NOT NULL,
                 recipe      TEXT NOT NULL,
                 size        INTEGER NOT NULL,
                 modified    INTEGER NOT NULL,
                 stage       TEXT NOT NULL,
                 work        TEXT,
                 staged      INTEGER NOT NULL DEFAULT 0,
                 new_size    INTEGER,
                 note        TEXT
             );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO queue (volume, volume_name, path, recipe, size, modified, stage)
             VALUES ('v', 'Backup', 'a.mkv', ?1, 10, 0, 'waiting')",
            [serde_json::to_string(&RECIPE).unwrap()],
        )
        .unwrap();
        let queue = Queue::with(db).unwrap();
        let entry = &queue.entries().unwrap()[0];
        assert_eq!((entry.estimate, entry.took), (None, None));
        queue.set_estimate(entry.id, 600).unwrap();
        queue.set_took(entry.id, 300).unwrap();
        queue.set(entry.id, Stage::Done, None).unwrap();
        assert_eq!(
            queue.paces().get(&RECIPE.encoder),
            Some(&Pace {
                taken: 300.,
                expected: 600.
            })
        );
    }

    #[test]
    fn runs_from_before_gain_why_they_ended() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runs (
                 id       INTEGER PRIMARY KEY AUTOINCREMENT,
                 pid      INTEGER NOT NULL,
                 started  INTEGER NOT NULL,
                 ended    INTEGER,
                 files    TEXT NOT NULL,
                 progress TEXT,
                 outcome  TEXT,
                 saved    INTEGER NOT NULL DEFAULT 0,
                 pause    INTEGER NOT NULL DEFAULT 0,
                 finish   INTEGER NOT NULL DEFAULT 0,
                 stop     INTEGER NOT NULL DEFAULT 0,
                 seen     INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO runs (pid, started, ended, files) VALUES (1, 0, 5, '[]');",
        )
        .unwrap();
        let queue = Queue::with(db).unwrap();
        let run = queue.latest_run().unwrap().unwrap();
        assert_eq!((run.ended, run.cut, run.away), (Some(5), false, Vec::new()));
        assert_eq!(queue.ask_for_worker().unwrap(), 1);
    }

    #[test]
    fn the_pace_follows_each_encoders_latest_files() {
        let queue = Queue::in_memory().unwrap();
        let add = |encoder: Encoder, took: u64, estimate: u64| {
            let recipe = serde_json::to_string(&Recipe { encoder, ..RECIPE }).unwrap();
            queue
                .db()
                .execute(
                    "INSERT INTO queue (volume, volume_name, path, recipe, size, modified,
                                        stage, estimate, took)
                     VALUES ('v', 'Backup', 'a.mkv', ?1, 10, 0, 'done', ?2, ?3)",
                    params![recipe, estimate as i64, took as i64],
                )
                .unwrap();
        };
        // Long ago the fast encoder ran slow; lately, at half its estimate.
        for _ in 0..5 {
            add(Encoder::Fast, 1000, 100);
        }
        for _ in 0..RECENT {
            add(Encoder::Fast, 50, 100);
        }
        add(Encoder::Smallest, 300, 100);
        let paces = queue.paces();
        assert_eq!(paces[&Encoder::Fast].ratio(), Some(0.5));
        assert_eq!(paces[&Encoder::Smallest].ratio(), Some(3.));
        assert_eq!(Pace::default().ratio(), None);
        let wild = Pace {
            taken: 1000.,
            expected: 1.,
        };
        assert_eq!(wild.ratio(), Some(10.));
    }
}
