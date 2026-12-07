//! Which disk a file is on, how to know that disk again, and how much room
//! it has.
//!
//! A removable disk can come back under another name ("/Volumes/Backup 1"),
//! so work that must outlast an unplugging remembers a file by its disk's
//! identity and its path within the disk, not by its full path.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

/// A mounted disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Stays the same each time the disk is mounted: the file system's
    /// own identifier where it has one.
    pub id: String,
    /// What the person calls it ("Backup").
    pub name: String,
    /// Where it is mounted now.
    pub mount: PathBuf,
}

impl Volume {
    /// The disk holding `path`, which must exist.
    pub fn of(path: &Path) -> Result<Volume> {
        Ok(Volume::at(mount_of(path)?))
    }

    /// The disk known as `id`, when it is mounted.
    pub fn mounted(id: &str) -> Option<Volume> {
        mounts()
            .into_iter()
            .map(Volume::at)
            .find(|volume| volume.id == id)
    }

    fn at(mount: PathBuf) -> Volume {
        let id = identity(&mount);
        let mount = reached_at(mount);
        Volume {
            id,
            name: name_of(&mount),
            mount,
        }
    }

    /// The disk as it is named in a sentence: “Backup”, or the startup
    /// disk, which has no name of its own here.
    pub fn called(&self) -> String {
        match self.mount.parent() {
            Some(_) => format!("“{}”", self.name),
            None => self.name.clone(),
        }
    }

    /// `path`, which is on this disk, as a path within it.
    pub fn relative(&self, path: &Path) -> Result<PathBuf> {
        path.strip_prefix(&self.mount)
            .map(Path::to_owned)
            .with_context(|| format!("{} is not on {}", path.display(), self.called()))
    }
}

/// Bytes free for new files on the disk holding `path`.
pub fn free(path: &Path) -> Result<u64> {
    let stat = statfs(path)?;
    Ok(stat.f_bavail as u64 * stat.f_bsize as u64)
}

/// Where the files of the disk mounted at `mount` are reached. The Mac
/// keeps the startup disk's files on a volume of their own, mounted out of
/// the way, and shows them under the root.
fn reached_at(mount: PathBuf) -> PathBuf {
    match mount == Path::new(STARTUP_DATA) {
        true => PathBuf::from("/"),
        false => mount,
    }
}

/// Where macOS mounts the volume holding the startup disk's own files.
const STARTUP_DATA: &str = "/System/Volumes/Data";

fn name_of(mount: &Path) -> String {
    match mount.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        // The startup disk is mounted at the root, which has no name.
        None => "the startup disk".to_owned(),
    }
}

fn statfs(path: &Path) -> Result<libc::statfs> {
    use std::os::unix::ffi::OsStrExt as _;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .context("a path cannot contain a NUL byte")?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `stat` is written before it
    // is read.
    if unsafe { libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("could not read the disk of {}", path.display()));
    }
    Ok(unsafe { stat.assume_init() })
}

/// Where the disk holding `path` is mounted.
#[cfg(target_os = "macos")]
fn mount_of(path: &Path) -> Result<PathBuf> {
    Ok(mount_point(&statfs(path)?))
}

#[cfg(target_os = "macos")]
fn mount_point(stat: &libc::statfs) -> PathBuf {
    use std::os::unix::ffi::OsStrExt as _;
    // SAFETY: the kernel NUL-terminates the mount point it reports.
    let name = unsafe { std::ffi::CStr::from_ptr(stat.f_mntonname.as_ptr()) };
    PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()))
}

/// Every mount point.
#[cfg(target_os = "macos")]
fn mounts() -> Vec<PathBuf> {
    // SAFETY: the first call only counts; the second fills at most the
    // buffer it is told about, and says how many entries it wrote.
    unsafe {
        let count = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
        if count <= 0 {
            return Vec::new();
        }
        let mut stats: Vec<libc::statfs> = Vec::with_capacity(count as usize);
        let bytes = (count as usize * std::mem::size_of::<libc::statfs>()) as libc::c_int;
        let filled = libc::getfsstat(stats.as_mut_ptr(), bytes, libc::MNT_NOWAIT);
        if filled <= 0 {
            return Vec::new();
        }
        stats.set_len((filled as usize).min(count as usize));
        stats.iter().map(mount_point).collect()
    }
}

/// The file system's own identifier for the disk mounted at `mount`, or
/// its mount point when it has none.
#[cfg(target_os = "macos")]
fn identity(mount: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    /// What `getattrlist` writes for a volume's UUID alone.
    #[repr(C, packed)]
    struct Reply {
        length: u32,
        uuid: [u8; 16],
    }
    let fallback = || format!("mount:{}", mount.display());
    let Ok(c_path) = std::ffi::CString::new(mount.as_os_str().as_bytes()) else {
        return fallback();
    };
    let mut wanted = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut reply = Reply {
        length: 0,
        uuid: [0; 16],
    };
    // SAFETY: `c_path` is NUL-terminated, and the kernel writes no more
    // than the size of `reply` it is given.
    let failed = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            (&raw mut wanted).cast(),
            (&raw mut reply).cast(),
            std::mem::size_of::<Reply>(),
            0,
        ) != 0
    };
    let uuid = reply.uuid;
    if failed || uuid == [0; 16] {
        return fallback();
    }
    uuid.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Elsewhere a disk is known by where it is mounted, found by walking up
/// from the path until the device changes.
#[cfg(not(target_os = "macos"))]
fn mount_of(path: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;
    let path = path.canonicalize()?;
    let device = std::fs::metadata(&path)?.dev();
    let mut mount = path.as_path();
    while let Some(parent) = mount.parent() {
        if std::fs::metadata(parent).map(|meta| meta.dev()).ok() != Some(device) {
            break;
        }
        mount = parent;
    }
    Ok(mount.to_owned())
}

#[cfg(not(target_os = "macos"))]
fn mounts() -> Vec<PathBuf> {
    std::fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(PathBuf::from)
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn identity(mount: &Path) -> String {
    format!("mount:{}", mount.display())
}

/// Checks that `path` has `needed` bytes free, naming the disk when not.
pub fn require(path: &Path, needed: u64) -> Result<()> {
    if free(path)? >= needed {
        return Ok(());
    }
    let name = Volume::of(path).map_or_else(|_| "the disk".to_owned(), |volume| volume.called());
    bail!("Not enough room on {name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_found_again_through_its_disk() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("film.mkv");
        std::fs::write(&file, "x").unwrap();
        // Temporary folders are reached through a link on the Mac.
        let file = file.canonicalize().unwrap();

        let volume = Volume::of(&file).unwrap();
        assert!(file.starts_with(&volume.mount));
        assert!(!volume.id.is_empty());
        let again = Volume::mounted(&volume.id).unwrap();
        assert_eq!(again, volume);
        let relative = volume.relative(&file).unwrap();
        assert_eq!(again.mount.join(relative), file);

        assert_eq!(Volume::mounted("no such disk"), None);
    }

    #[test]
    fn disks_are_named_as_they_read_in_a_sentence() {
        let backup = Volume {
            id: "a".into(),
            name: "Backup".into(),
            mount: "/Volumes/Backup".into(),
        };
        assert_eq!(backup.called(), "“Backup”");
        assert!(
            backup
                .relative(Path::new("/Volumes/Other/film.mkv"))
                .is_err()
        );
        let startup = Volume::at(PathBuf::from("/"));
        assert_eq!(startup.called(), "the startup disk");
        // The startup disk's files are reached under the root.
        assert_eq!(reached_at(PathBuf::from(STARTUP_DATA)), Path::new("/"));
    }

    #[test]
    fn room_is_measured_and_required() {
        let dir = tempfile::tempdir().unwrap();
        let room = free(dir.path()).unwrap();
        assert!(room > 0);
        require(dir.path(), 1).unwrap();
        let err = require(dir.path(), u64::MAX).unwrap_err();
        assert!(err.to_string().starts_with("Not enough room on "), "{err}");
        assert!(free(Path::new("/no/such/disk")).is_err());
    }
}
