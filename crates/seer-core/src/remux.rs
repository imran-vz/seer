//! Rewrites a file with some streams left out or renamed. Packets are copied
//! as they are, so nothing is re-encoded and quality is untouched.

use crate::bitrate::Cancelled;
use crate::job;
use anyhow::{Context, Result, bail};
use ff::ffi;
use ffmpeg_the_third as ff;
use std::collections::HashMap;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// What to change while copying a file. Everything not named is kept.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Edits {
    /// Indexes of streams to leave out.
    pub remove: Vec<usize>,
    /// New titles by stream index. `None` removes the title.
    pub titles: HashMap<usize, Option<String>>,
    /// A new title for the file as a whole. `Some(None)` removes it.
    pub container_title: Option<Option<String>>,
    /// A new name for the file, in the folder it is in: "Anjaan (2014).mkv".
    pub file_name: Option<String>,
}

impl Edits {
    pub fn is_empty(&self) -> bool {
        !self.rewrites() && self.file_name.is_none()
    }

    /// Whether the file's contents change, so it has to be copied. A new
    /// name alone is only a rename.
    pub fn rewrites(&self) -> bool {
        !self.remove.is_empty() || !self.titles.is_empty() || self.container_title.is_some()
    }
}

/// Copies `input` to `output` with `edits` applied. Container tags, stream
/// tags, dispositions and chapters are kept. On failure or cancellation the
/// partial output is deleted.
pub fn copy_with(
    input: &Path,
    output: &Path,
    edits: &Edits,
    cancel: &AtomicBool,
    progress: impl FnMut(f32),
) -> Result<()> {
    let result = copy(input, output, edits, cancel, progress);
    if result.is_err() {
        std::fs::remove_file(output).ok();
    }
    result
}

/// Sets or removes the "title" entry of a libav dictionary.
///
/// # Safety
/// `dict` must point to a dictionary pointer owned by an open context.
unsafe fn set_title(dict: *mut *mut ffi::AVDictionary, title: Option<&str>) -> Result<()> {
    let value = title
        .map(CString::new)
        .transpose()
        .context("a title cannot contain a NUL byte")?;
    // A null value deletes the entry.
    let value = value.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
    if unsafe { ffi::av_dict_set(dict, c"title".as_ptr(), value, 0) } < 0 {
        bail!("could not change a title");
    }
    Ok(())
}

fn copy(
    input: &Path,
    output: &Path,
    edits: &Edits,
    cancel: &AtomicBool,
    mut progress: impl FnMut(f32),
) -> Result<()> {
    if edits.is_empty() {
        bail!("there is nothing to change");
    }
    let remove = &edits.remove;

    let mut source =
        ff::format::input(input).with_context(|| format!("could not read {}", input.display()))?;
    let mut target = ff::format::output(output)
        .with_context(|| format!("could not create {}", output.display()))?;

    let duration = crate::probe::seconds(source.duration());

    // Output index for each input stream that is kept.
    let mut mapping: Vec<Option<usize>> = vec![None; source.nb_streams() as usize];
    let mut kept = 0;
    for stream in source.streams() {
        if remove.contains(&stream.index()) {
            continue;
        }
        let to = clone_stream(&mut target, &stream)?;
        if let Some(title) = edits.titles.get(&stream.index()) {
            // SAFETY: `to` is a stream of `target`, which is open.
            unsafe { set_title(&mut (*to).metadata, title.as_deref())? };
        }
        mapping[stream.index()] = Some(kept);
        kept += 1;
    }
    if kept == 0 {
        bail!("a file must keep at least one stream");
    }
    if !remove.is_empty() && kept == mapping.len() {
        bail!("none of the chosen streams exist in this file");
    }

    carry_over(&source, &mut target)?;
    if let Some(title) = &edits.container_title {
        // SAFETY: `target` is open and owns its metadata.
        unsafe { set_title(&mut (*target.as_mut_ptr()).metadata, title.as_deref())? };
    }

    target
        .write_header()
        .context("could not write the output header")?;
    let mut passage = Passage::new(&target);

    let mut count = 0u64;
    let mut last_report = -1.0f32;
    for item in source.packets() {
        let (stream, packet) = item.context("could not read a packet")?;
        let Some(index) = mapping.get(stream.index()).copied().flatten() else {
            continue;
        };
        let from = stream.time_base();

        count += 1;
        if count.is_multiple_of(256) {
            if cancel.load(Ordering::Relaxed) {
                bail!(Cancelled);
            }
            if let (true, Some(ts)) = (duration > 0.0, packet.dts().or(packet.pts())) {
                let fraction = (ts as f64 * f64::from(from) / duration).clamp(0.0, 1.0) as f32;
                if fraction - last_report >= 0.005 {
                    last_report = fraction;
                    progress(fraction);
                }
            }
        }

        passage.write(packet, from, index, &mut target)?;
    }
    target
        .write_trailer()
        .context("could not finish the output")?;
    progress(1.0);
    Ok(())
}

/// Adds to `target` a stream that will carry `stream`'s packets as they
/// are: its parameters, timing, tags and dispositions.
pub(crate) fn clone_stream(
    target: &mut ff::format::context::Output,
    stream: &ff::Stream,
) -> Result<*mut ffi::AVStream> {
    // SAFETY: both contexts are open and outlive these pointers; the new
    // stream is owned by `target`.
    unsafe {
        let from = stream.as_ptr();
        let to = ffi::avformat_new_stream(target.as_mut_ptr(), std::ptr::null());
        if to.is_null() {
            bail!("could not add a stream to the output");
        }
        if ffi::avcodec_parameters_copy((*to).codecpar, (*from).codecpar) < 0 {
            bail!("could not copy stream {} parameters", stream.index());
        }
        // Let the muxer pick the tag that suits the output container.
        (*(*to).codecpar).codec_tag = 0;
        (*to).time_base = (*from).time_base;
        (*to).avg_frame_rate = (*from).avg_frame_rate;
        (*to).sample_aspect_ratio = (*from).sample_aspect_ratio;
        (*to).disposition = (*from).disposition;
        ffi::av_dict_copy(&mut (*to).metadata, (*from).metadata, 0);
        Ok(to)
    }
}

/// Gives `target` the tags and chapters of `source`.
pub(crate) fn carry_over(
    source: &ff::format::context::Input,
    target: &mut ff::format::context::Output,
) -> Result<()> {
    // SAFETY: both contexts are open; the dictionary is copied, not shared.
    unsafe {
        ffi::av_dict_copy(
            &mut (*target.as_mut_ptr()).metadata,
            (*source.as_ptr()).metadata,
            0,
        );
    }
    let chapters: Vec<_> = source
        .chapters()
        .map(|c| {
            let title = c.metadata().get("title").unwrap_or("").to_owned();
            (c.id(), c.time_base(), c.start(), c.end(), title)
        })
        .collect();
    for (id, time_base, start, end, title) in chapters {
        target.add_chapter(id, time_base, start, end, &title)?;
    }
    Ok(())
}

/// Writes packets into an output as they were read, with timestamps the
/// muxer accepts ([`settle`]). Made once the header is written.
pub(crate) struct Passage {
    time_bases: Vec<ff::Rational>,
    /// Whether this container lets two packets of a stream share a decode
    /// time (Matroska does; MP4 doesn't).
    shared_dts: bool,
    /// The last decode time written to each output stream.
    last_dts: Vec<Option<i64>>,
}

impl Passage {
    pub(crate) fn new(target: &ff::format::context::Output) -> Passage {
        // The muxer may have changed time bases while writing the header.
        let time_bases: Vec<_> = target.streams().map(|s| s.time_base()).collect();
        // SAFETY: `target` is open and its output format outlives it.
        let flags = unsafe { (*(*target.as_ptr()).oformat).flags };
        Passage {
            last_dts: vec![None; time_bases.len()],
            time_bases,
            shared_dts: flags & ffi::AVFMT_TS_NONSTRICT != 0,
        }
    }

    /// The time base of output stream `index`.
    pub(crate) fn time_base(&self, index: usize) -> ff::Rational {
        self.time_bases[index]
    }

    /// Writes `packet`, read from a stream counting in `from`, as part of
    /// output stream `index`.
    pub(crate) fn write(
        &mut self,
        mut packet: ff::Packet,
        from: ff::Rational,
        index: usize,
        target: &mut ff::format::context::Output,
    ) -> Result<()> {
        packet.rescale_ts(from, self.time_bases[index]);
        let (pts, dts) = settle(
            packet.pts(),
            packet.dts(),
            self.last_dts[index],
            self.shared_dts,
        );
        packet.set_pts(pts);
        packet.set_dts(dts);
        if dts.is_some() {
            self.last_dts[index] = dts;
        }
        packet.set_position(-1);
        packet.set_stream(index);
        packet
            .write_interleaved(target)
            .context("could not write a packet")
    }
}

/// Timestamps (presentation, decode) for a packet that the muxer accepts,
/// given the last decode time written to its stream.
///
/// Matroska stores only presentation times, so the demuxer has to work out
/// decode times, and in a stream with B-frames it leaves the first few
/// after a key frame unset. Handed on as they are, the muxer guesses them,
/// and the next real one can come out earlier than its guess, which it
/// refuses. A missing decode time becomes the last one, or the next after
/// it in a container where two may not be equal; never later than the
/// packet is shown. Presentation times are left alone unless a decode time
/// that would otherwise run backwards forces them up, as `ffmpeg` does.
fn settle(
    pts: Option<i64>,
    dts: Option<i64>,
    last: Option<i64>,
    shared: bool,
) -> (Option<i64>, Option<i64>) {
    let Some(last) = last else {
        // The stream's first packet sets the pace.
        return (pts, dts.or(pts));
    };
    let floor = if shared { last } else { last + 1 };
    // A packet can't be decoded after it is shown.
    let wanted = match (dts, pts) {
        (Some(dts), Some(pts)) => dts.min(pts),
        (Some(dts), None) => dts,
        (None, Some(pts)) => floor.min(pts),
        (None, None) => floor,
    };
    let dts = wanted.max(floor);
    (pts.map(|pts| pts.max(dts)), Some(dts))
}

/// Applies `edits` to a file in place, and gives it its new name if it has
/// one.
///
/// The new file is written beside the original and only swapped in once it
/// is complete. The original goes to the Trash, so the change can be undone.
/// A file that is only renamed is renamed, not copied. A name that another
/// file already has is refused before anything is touched.
pub fn rewrite(
    path: &Path,
    edits: &Edits,
    cancel: &AtomicBool,
    mut progress: impl FnMut(f32),
) -> Result<()> {
    let target = match &edits.file_name {
        Some(name) => renamed(path, name)?,
        None => path.to_owned(),
    };
    if !edits.rewrites() {
        if target != path {
            rename_file(path, &target).context("could not rename the file")?;
        }
        progress(1.);
        return Ok(());
    }
    let temporary = partial_path(path);
    copy_with(path, &temporary, edits, cancel, progress)?;
    if let Err(e) = crate::fs::trash(&[path.to_owned()]) {
        std::fs::remove_file(&temporary).ok();
        return Err(e).context("could not move the original to the Trash");
    }
    std::fs::rename(&temporary, &target).context("could not put the new file in place")
}

/// Refuse a destination created between the review and the rename, even
/// between the last check and the system call.
#[cfg(target_os = "macos")]
fn rename_file(path: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = CString::new(path.as_os_str().as_bytes())?;
    let to = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and live through the call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
use std::fs::rename as rename_file;

/// Where `path` goes when it is named `name`, in the same folder. Refused
/// when the name can't be a file's, or another file already has it. A
/// change of capitals only is allowed: on a disk that ignores case, as the
/// Mac's does, the file already there is this one.
pub fn renamed(path: &Path, name: &str) -> Result<PathBuf> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        bail!("“{name}” can’t be a file’s name");
    }
    let target = path.with_file_name(name);
    let same_file = || -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            match (path.symlink_metadata(), target.symlink_metadata()) {
                (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
                _ => false,
            }
        }
        #[cfg(not(unix))]
        {
            let old = path
                .file_name()
                .map(|old| old.to_string_lossy().to_lowercase());
            old.as_deref() == Some(name.to_lowercase().as_str())
        }
    };
    if target != path && target.symlink_metadata().is_ok() && !same_file() {
        bail!("there is already a file named “{name}”");
    }
    Ok(target)
}

/// Applies each file's edits in place, in turn, as one job: an item per
/// file on `progress`, measured in the bytes of each file read. One at a
/// time, since each is a full copy of its file and disks do not thank you
/// for several at once. Once `progress` is stopped, the file in hand is
/// left as it was and the rest are not begun.
pub fn rewrite_all(files: &[(PathBuf, Edits)], progress: &job::Progress) -> job::Outcome {
    let paths: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
    progress.list(&paths);
    let sizes: Vec<u64> = paths
        .iter()
        .map(|path| std::fs::metadata(path).map_or(0, |meta| meta.len()))
        .collect();
    for (index, size) in sizes.iter().enumerate() {
        progress.size(index, *size, 1);
    }
    let mut outcome = job::Outcome::default();
    for (index, (path, edits)) in files.iter().enumerate() {
        if progress.cancelled() {
            outcome.cancelled = true;
            break;
        }
        let name = crate::mtp::name_of(path);
        progress.stage(index, job::Stage::Active);
        progress.begin_file(&name);
        // Bytes counted so far for this file, so its share is counted once.
        let mut counted = 0u64;
        let size = sizes[index];
        let result = rewrite(path, edits, progress.stop_flag(), |fraction| {
            let now = (f64::from(fraction) * size as f64) as u64;
            if now > counted {
                progress.add(now - counted);
                counted = now;
            }
        });
        match result {
            Err(e) if e.is::<Cancelled>() => {
                progress.stage(index, job::Stage::Waiting);
                outcome.cancelled = true;
                break;
            }
            result => {
                // Done or not, the file has been dealt with: the bar moves on.
                progress.add(size.saturating_sub(counted));
                progress.end_files(1);
                match result {
                    Ok(()) => {
                        progress.stage(index, job::Stage::Done);
                        outcome.done += 1;
                    }
                    Err(e) => outcome.fail(progress, index, name, &e),
                }
            }
        }
    }
    outcome
}

/// Where the new copy of `path` is written until it is complete: a hidden
/// path next to it with the same extension, so FFmpeg picks the same
/// container.
pub fn partial_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut name = format!(".{stem}.seer-partial");
    if let Some(ext) = path.extension() {
        name = format!("{name}.{}", ext.to_string_lossy());
    }
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::{Edits, rewrite, settle};
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_new_name_alone_renames_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("anjaan.2014.1080p.mkv");
        std::fs::write(&from, b"not even a video").unwrap();
        let edits = Edits {
            file_name: Some("Anjaan (2014).mkv".to_owned()),
            ..Edits::default()
        };
        assert!(!edits.is_empty() && !edits.rewrites());
        let mut ended = 0.;
        rewrite(&from, &edits, &AtomicBool::new(false), |f| ended = f).unwrap();
        assert!(!from.exists());
        let to = dir.path().join("Anjaan (2014).mkv");
        assert_eq!(std::fs::read(&to).unwrap(), b"not even a video");
        assert_eq!(ended, 1.);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn exclusive_rename_allows_a_case_change_but_never_replaces_a_new_arrival() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("film.mkv");
        let to = dir.path().join("Film.mkv");
        std::fs::write(&from, b"source").unwrap();
        super::rename_file(&from, &to).unwrap();
        assert_eq!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path(),
            to
        );
        let taken = dir.path().join("other.mkv");
        std::fs::write(&taken, b"other").unwrap();
        assert!(super::rename_file(&to, &taken).is_err());
        assert_eq!(std::fs::read(&taken).unwrap(), b"other");
    }

    #[test]
    fn a_name_that_is_taken_is_refused_and_nothing_moves() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("a.mkv");
        let other = dir.path().join("b.mkv");
        std::fs::write(&from, b"a").unwrap();
        std::fs::write(&other, b"b").unwrap();
        let edits = Edits {
            file_name: Some("b.mkv".to_owned()),
            ..Edits::default()
        };
        let error = rewrite(&from, &edits, &AtomicBool::new(false), |_| {}).unwrap_err();
        assert!(error.to_string().contains("already a file named"));
        assert_eq!(std::fs::read(&from).unwrap(), b"a");
        assert_eq!(std::fs::read(&other).unwrap(), b"b");
        // A name with a slash would be another folder.
        let edits = Edits {
            file_name: Some("x/y.mkv".to_owned()),
            ..Edits::default()
        };
        assert!(rewrite(&from, &edits, &AtomicBool::new(false), |_| {}).is_err());
        assert!(from.exists());
    }

    /// Runs packets through `settle` as `copy` does, keeping the last
    /// decode time per stream.
    fn settled(packets: &[(i64, Option<i64>)], shared: bool) -> Vec<(i64, i64)> {
        let mut last = None;
        packets
            .iter()
            .map(|&(pts, dts)| {
                let (pts, dts) = settle(Some(pts), dts, last, shared);
                last = dts;
                (pts.unwrap(), dts.unwrap())
            })
            .collect()
    }

    fn valid(packets: &[(i64, i64)], shared: bool) -> bool {
        packets.iter().all(|(pts, dts)| dts <= pts)
            && packets.windows(2).all(|pair| match shared {
                true => pair[0].1 <= pair[1].1,
                false => pair[0].1 < pair[1].1,
            })
    }

    #[test]
    fn b_frames_without_decode_times_keep_their_presentation_times() {
        // The first packets of a Matroska HEVC stream with B-frames, as
        // the demuxer gives them: the decode times after the key frame are
        // missing, and the first real one is earlier than a guess would be.
        let dorothy = [
            (0, Some(0)),
            (167, None),
            (83, None),
            (82, Some(82)),
            (125, Some(83)),
            (333, Some(125)),
        ];
        let mandaadi = [
            (0, Some(0)),
            (667, None),
            (333, None),
            (167, None),
            (124, None),
            (124, Some(124)),
            (125, Some(124)),
        ];
        for packets in [&dorothy[..], &mandaadi[..]] {
            let out = settled(packets, true);
            assert!(valid(&out, true), "{out:?}");
            let shown: Vec<i64> = out.iter().map(|(pts, _)| *pts).collect();
            let given: Vec<i64> = packets.iter().map(|(pts, _)| *pts).collect();
            assert_eq!(shown, given, "presentation times moved");
        }
    }

    #[test]
    fn decode_times_never_run_backwards() {
        let packets = [(0, Some(0)), (10, Some(10)), (12, Some(5)), (20, None)];
        let shared = settled(&packets, true);
        assert!(valid(&shared, true), "{shared:?}");
        assert_eq!(shared[2], (12, 10));
        let strict = settled(&packets, false);
        assert!(valid(&strict, false), "{strict:?}");
        assert_eq!(strict[2], (12, 11));
    }

    #[test]
    fn a_decode_time_after_presentation_is_pulled_back() {
        assert_eq!(
            settle(Some(40), Some(50), Some(30), true),
            (Some(40), Some(40))
        );
        // When nothing else fits, presentation moves up to the floor.
        assert_eq!(
            settle(Some(20), None, Some(30), false),
            (Some(31), Some(31))
        );
    }
}
