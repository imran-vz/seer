//! End-to-end checks against a real file generated with the ffmpeg binary.
//! Skipped when ffmpeg is not installed.

use seer_core::audio::Rule;
use seer_core::probe::StreamKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

fn sample(dir: &Path) -> Option<PathBuf> {
    let out = dir.join("sample.mkv");
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25:duration=6",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6"])
        .args(["-f", "lavfi", "-i", "sine=frequency=880:duration=6"])
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a"])
        .args([
            "-c:v", "mpeg4", "-b:v", "800k", "-c:a", "aac", "-b:a", "96k",
        ])
        .args([
            "-metadata",
            "title=Sample",
            "-metadata:s:a:0",
            "language=eng",
        ])
        .args([
            "-metadata:s:a:1",
            "language=fra",
            "-metadata:s:a:1",
            "title=Commentary",
        ])
        .args(["-disposition:a:1", "comment"])
        .arg(&out)
        .status()
        .ok()?;
    status.success().then_some(out)
}

#[test]
fn probe_and_bitrate() {
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = sample(dir.path()) else {
        eprintln!("ffmpeg not available; skipping");
        return;
    };

    let info = seer_core::probe::probe(&path).unwrap();
    assert!(info.container.contains("matroska"));
    assert!(
        (info.duration - 6.0).abs() < 0.2,
        "duration {}",
        info.duration
    );
    assert_eq!(info.streams.len(), 3);
    assert!(
        info.tags
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("title") && v == "Sample")
    );

    let video = info.primary_video().unwrap();
    assert_eq!(video.codec, "mpeg4");
    assert_eq!((video.width, video.height), (Some(640), Some(360)));
    assert_eq!(video.frame_rate, Some(25.0));
    assert_eq!(video.pixel_format.as_deref(), Some("yuv420p"));

    let audio: Vec<_> = info.streams_of(StreamKind::Audio).collect();
    assert_eq!(audio.len(), 2);
    assert_eq!(audio[0].codec, "aac");
    assert_eq!(audio[0].language.as_deref(), Some("eng"));
    assert_eq!(audio[0].sample_rate, Some(44_100));
    assert_eq!(audio[0].channels, Some(1));
    assert_eq!(audio[1].title.as_deref(), Some("Commentary"));
    assert!(audio[1].flags.commentary);

    let mut reports = 0;
    let analysis =
        seer_core::bitrate::analyze(&path, &AtomicBool::new(false), |_| reports += 1).unwrap();
    assert!(reports >= 1);
    assert_eq!(analysis.streams.len(), 3);
    assert_eq!(
        analysis.streams[0].kind,
        StreamKind::Video,
        "video is the largest stream"
    );
    assert_eq!(
        analysis.overall.len(),
        (analysis.duration / analysis.interval).round() as usize
    );
    assert!(analysis.stats.min > 0, "no empty interval at the end");

    // Summed packet bytes must account for nearly the whole file.
    let bytes: u64 = analysis.streams.iter().map(|s| s.total_bytes).sum();
    let file = std::fs::metadata(&path).unwrap().len();
    assert!(bytes <= file && bytes > file * 9 / 10, "{bytes} of {file}");
    let expected = bytes as f64 * 8.0 / analysis.duration;
    assert!((analysis.stats.average as f64 - expected).abs() < 1.0);
    assert!(analysis.stats.max >= analysis.stats.average);
    assert!(analysis.stats.min <= analysis.stats.median);

    // Fingerprint and cache round trip of a real result.
    let fp = seer_core::fingerprint::fingerprint(&path).unwrap();
    let cache = seer_core::cache::Cache::in_memory().unwrap();
    cache.put(&path, "probe", &fp, &info).unwrap();
    assert_eq!(cache.get(&path, "probe", &fp), Some(info));
}

#[test]
fn cancel_stops_analysis() {
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = sample(dir.path()) else {
        return;
    };
    let err = seer_core::bitrate::analyze(&path, &AtomicBool::new(true), |_| {}).unwrap_err();
    assert!(
        err.downcast_ref::<seer_core::bitrate::Cancelled>()
            .is_some()
    );
}

#[test]
fn probe_rejects_non_media() {
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, "").unwrap();
    assert!(seer_core::probe::probe(&path).is_err());
}

#[test]
fn copy_without_streams() {
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = sample(dir.path()) else {
        return;
    };
    let out = dir.path().join("pruned.mkv");
    let cancel = AtomicBool::new(false);
    let without = |out: &Path, remove: &[usize]| {
        let edits = seer_core::remux::Edits {
            remove: remove.to_vec(),
            ..Default::default()
        };
        seer_core::remux::copy_with(&path, out, &edits, &cancel, |_| {})
    };

    // Drop the commentary track (stream 2).
    without(&out, &[2]).unwrap();
    let before = seer_core::probe::probe(&path).unwrap();
    let after = seer_core::probe::probe(&out).unwrap();
    assert_eq!(after.streams.len(), 2);
    assert!((after.duration - before.duration).abs() < 0.1);
    assert!(
        after
            .tags
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("title") && v == "Sample")
    );
    let audio: Vec<_> = after.streams_of(StreamKind::Audio).collect();
    assert_eq!(audio.len(), 1);
    assert_eq!(audio[0].language.as_deref(), Some("eng"));
    assert_eq!(after.primary_video().unwrap().codec, "mpeg4");

    // The kept streams carry exactly the bytes they had before.
    let bytes = |p: &Path| {
        let a = seer_core::bitrate::analyze(p, &cancel, |_| {}).unwrap();
        let mut sizes: Vec<_> = a
            .streams
            .iter()
            .map(|s| (s.codec.clone(), s.language.clone(), s.total_bytes))
            .collect();
        sizes.sort();
        sizes
    };
    let mut original = bytes(&path);
    original.retain(|(_, language, _)| language.as_deref() != Some("fra"));
    assert_eq!(original, bytes(&out));

    // Refusals leave nothing behind.
    let none = dir.path().join("none.mkv");
    assert!(without(&none, &[0, 1, 2]).is_err());
    assert!(without(&none, &[9]).is_err());
    assert!(!none.exists());
}

#[test]
fn retitles_streams_without_touching_their_data() {
    use seer_core::remux::{Edits, copy_with};
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = sample(dir.path()) else {
        return;
    };
    let out = dir.path().join("retitled.mkv");
    let cancel = AtomicBool::new(false);

    let edits = Edits {
        remove: Vec::new(),
        // Name the video, and strip the name from the commentary track.
        titles: [(0, Some("360p MPEG-4".to_owned())), (2, None)].into(),
        container_title: Some(None),
        file_name: None,
    };
    copy_with(&path, &out, &edits, &cancel, |_| {}).unwrap();

    let before = seer_core::probe::probe(&path).unwrap();
    let after = seer_core::probe::probe(&out).unwrap();
    assert_eq!(after.streams.len(), 3);
    assert_eq!(after.streams[0].title.as_deref(), Some("360p MPEG-4"));
    assert_eq!(before.streams[2].title.as_deref(), Some("Commentary"));
    assert_eq!(after.streams[2].title, None);
    assert!(
        !after
            .tags
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("title"))
    );
    // Everything else about the streams survives.
    assert_eq!(after.streams[2].language.as_deref(), Some("fra"));
    assert!(after.streams[2].flags.commentary);

    let bytes = |p: &Path| {
        let a = seer_core::bitrate::analyze(p, &cancel, |_| {}).unwrap();
        let mut sizes: Vec<_> = a
            .streams
            .iter()
            .map(|s| (s.stream_index, s.total_bytes))
            .collect();
        sizes.sort();
        sizes
    };
    assert_eq!(bytes(&path), bytes(&out));

    // No edits is an error, not a silent copy.
    assert!(
        copy_with(
            &path,
            &dir.path().join("none.mkv"),
            &Edits::default(),
            &cancel,
            |_| {}
        )
        .is_err()
    );
}

#[test]
fn a_batch_of_rewrites_reports_each_file() {
    use seer_core::job::{Progress, Stage};
    use seer_core::remux::{Edits, rewrite_all};
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    // A success would send the original to the real Trash, so only the
    // ways a batch ends early are tried here.
    let broken = dir.path().join("broken.mkv");
    std::fs::write(&broken, b"not a video").unwrap();
    let edits = Edits {
        container_title: Some(None),
        ..Default::default()
    };
    let files = vec![(broken.clone(), edits.clone()), (broken.clone(), edits)];

    // A file that can't be rewritten fails alone; the next is still tried.
    let progress = Progress::default();
    let outcome = rewrite_all(&files, &progress);
    assert_eq!(outcome.done, 0);
    assert_eq!(outcome.failed.len(), 2);
    assert!(!outcome.cancelled);
    let items = progress.items(0, 2);
    assert!(matches!(items[0].stage, Stage::Failed(_)), "{items:?}");
    assert_eq!(items[0].name, "broken.mkv");
    assert!((progress.fraction() - 1.).abs() < f32::EPSILON);
    assert_eq!(std::fs::read(&broken).unwrap(), b"not a video");

    // Stopped before it starts, nothing is begun.
    let stopped = Progress::default();
    stopped.cancel();
    let outcome = rewrite_all(&files, &stopped);
    assert!(outcome.cancelled);
    assert!(outcome.failed.is_empty());
    assert!(
        stopped
            .items(0, 2)
            .iter()
            .all(|item| item.stage == Stage::Waiting)
    );
}

#[test]
fn stills_spread_across_a_video_and_keep_its_shape() {
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = sample(dir.path()) else {
        eprintln!("ffmpeg not available; skipping");
        return;
    };
    let mut stills = Vec::new();
    seer_core::frames::stills(&path, 4, 320, |still| {
        stills.push(still);
        true
    })
    .unwrap();
    assert_eq!(stills.len(), 4);
    for still in &stills {
        // 640×360 is 16:9, so 320 wide is 180 tall.
        assert_eq!((still.width, still.height), (320, 180));
        assert_eq!(still.bgra.len(), 320 * 180 * 4);
    }
    let times: Vec<f64> = stills.iter().map(|s| s.at).collect();
    assert!(times.windows(2).all(|w| w[0] < w[1]), "{times:?}");
    assert!(times[0] > 0. && times[3] < 6., "{times:?}");

    // Stopping early is honoured.
    let mut seen = 0;
    seer_core::frames::stills(&path, 4, 320, |_| {
        seen += 1;
        false
    })
    .unwrap();
    assert_eq!(seen, 1);

    // The sample has no cover art.
    assert!(seer_core::frames::cover(&path, 320).unwrap().is_none());
}

/// Re-encodes the sample's video at half its size with `encoder`, when
/// the FFmpeg in use has it, and checks what came out.
fn reencodes_with(encoder: seer_core::transcode::Encoder, codec: &str) {
    use seer_core::transcode::{self, Quality, Recipe};
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = sample(dir.path()) else {
        return;
    };
    if !encoder.available() {
        eprintln!("no {codec} encoder in this FFmpeg; skipping");
        return;
    }
    let before = seer_core::probe::probe(&path).unwrap();
    let recipe = Recipe {
        stream: 0,
        width: 320,
        height: 180,
        encoder,
        quality: Quality::Balanced,
        audio: Rule::Keep,
    };
    let out = dir.path().join("smaller.mkv");
    let mut last = 0.;
    transcode::encode(&path, &out, &recipe, &AtomicBool::new(false), |fraction| {
        assert!(fraction >= last, "progress went backwards");
        last = fraction;
    })
    .unwrap();
    assert_eq!(last, 1.);

    let after = seer_core::probe::probe(&out).unwrap();
    let video = after.primary_video().unwrap();
    assert_eq!(video.codec, codec);
    assert_eq!((video.width, video.height), (Some(320), Some(180)));
    assert_eq!(video.bit_depth, Some(10));
    assert_eq!(video.frame_rate, Some(25.0));
    // Everything else is as it was.
    assert_eq!(after.streams.len(), 3);
    assert!((after.duration - before.duration).abs() < 0.2);
    assert!(
        after
            .tags
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("title") && v == "Sample")
    );
    for (was, is) in before.streams.iter().zip(&after.streams).skip(1) {
        assert_eq!(is.codec, was.codec);
        assert_eq!(is.language, was.language);
        assert_eq!(is.title, was.title);
        assert_eq!(is.flags, was.flags);
    }
    // The sizes the original's video was tagged with are not carried over.
    assert!(!video.tags.iter().any(|(k, _)| k.starts_with("NUMBER_OF_")));
    assert!(std::fs::metadata(&out).unwrap().len() < std::fs::metadata(&path).unwrap().len());
    transcode::verify(&before, &out, &recipe).unwrap();
}

#[test]
fn reencodes_video_on_hardware_and_copies_the_rest() {
    reencodes_with(seer_core::transcode::Encoder::Fast, "hevc");
}

#[test]
fn reencodes_video_to_av1_and_copies_the_rest() {
    reencodes_with(seer_core::transcode::Encoder::Smallest, "av1");
}

#[test]
fn a_stopped_or_pointless_encode_leaves_nothing_behind() {
    use seer_core::transcode::{self, Encoder, Quality, Recipe};
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = sample(dir.path()) else {
        return;
    };
    if !Encoder::Fast.available() {
        return;
    }
    let recipe = Recipe {
        stream: 0,
        width: 320,
        height: 180,
        encoder: Encoder::Fast,
        quality: Quality::Balanced,
        audio: Rule::Keep,
    };
    let out = dir.path().join("stopped.mkv");
    let err = transcode::encode(&path, &out, &recipe, &AtomicBool::new(true), |_| {}).unwrap_err();
    assert!(err.is::<seer_core::bitrate::Cancelled>(), "{err:#}");
    assert!(!out.exists());

    // An audio stream is not a picture to encode.
    let err = transcode::encode(
        &path,
        &out,
        &Recipe {
            stream: 1,
            ..recipe
        },
        &AtomicBool::new(false),
        |_| {},
    )
    .unwrap_err();
    assert!(err.to_string().contains("not a video"), "{err:#}");
    assert!(!out.exists());

    // A file that can't shrink: its copy at four times the size.
    let big = Recipe {
        width: 2560,
        height: 1440,
        quality: Quality::Higher,
        audio: Rule::Keep,
        ..recipe
    };
    let err = transcode::encode(&path, &out, &big, &AtomicBool::new(false), |_| {}).unwrap_err();
    assert!(err.is::<transcode::NotSmaller>(), "{err:#}");
    assert!(!out.exists());
}

/// Queues the sample and runs the queue, with new files written in a
/// working folder (`staged`) or beside the original.
fn a_queued_file_is_swapped_in(staged: bool) {
    use seer_core::job::Progress;
    use seer_core::queue::{self, Controls, Queue, Stage, Workplace};
    use seer_core::transcode::{Encoder, Quality, Recipe};
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = sample(dir.path()) else {
        return;
    };
    if !Encoder::Fast.available() {
        return;
    }
    let before = std::fs::metadata(&path).unwrap().len();
    let workplace = Workplace {
        folder: dir.path().join("work"),
        // A reserve no disk has sends the new file beside the original.
        reserve: if staged { 0 } else { u64::MAX },
    };
    let queue = Queue::open(&dir.path().join("queue.sqlite")).unwrap();
    let recipe = Recipe {
        stream: 0,
        width: 320,
        height: 180,
        encoder: Encoder::Fast,
        quality: Quality::Balanced,
        audio: Rule::Keep,
    };
    let entry = queue.add(&path, &recipe).unwrap();

    let progress = Progress::default();
    let outcome = queue::run(&queue, &workplace, &progress, &Controls::default());
    assert_eq!(outcome.done, 1, "{:?}", outcome.failed);
    assert!(outcome.failed.is_empty() && !outcome.cancelled);
    assert_eq!(progress.fraction(), 1.);

    // The new file has the original's name, and nothing else is left.
    let info = seer_core::probe::probe(&path).unwrap();
    assert_eq!(info.primary_video().unwrap().codec, "hevc");
    assert_eq!(info.streams.len(), 3);
    let after = std::fs::metadata(&path).unwrap().len();
    assert!(after < before);
    assert!(!seer_core::remux::partial_path(&path).exists());
    let left: Vec<_> = std::fs::read_dir(&workplace.folder)
        .map(|listing| listing.flatten().collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");

    let entry = queue.entry(entry.id).unwrap().unwrap();
    assert_eq!(entry.stage, Stage::Done);
    assert_eq!(entry.new_size, Some(after));
    assert!(queue.unfinished().unwrap().is_empty());
    // Nothing left to do: a second run is empty.
    let again = queue::run(
        &queue,
        &workplace,
        &Progress::default(),
        &Controls::default(),
    );
    assert_eq!((again.done, again.failed.len()), (0, 0));
}

#[test]
fn a_queued_file_is_encoded_in_the_working_folder_and_swapped_in() {
    a_queued_file_is_swapped_in(true);
}

#[test]
fn a_queued_file_is_encoded_beside_itself_when_there_is_no_room_to_stage() {
    a_queued_file_is_swapped_in(false);
}

#[test]
fn a_queued_file_that_cannot_shrink_is_skipped_and_untouched() {
    use seer_core::job::Progress;
    use seer_core::queue::{self, Controls, Queue, Stage, Workplace};
    use seer_core::transcode::{Encoder, Quality, Recipe};
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = sample(dir.path()) else {
        return;
    };
    if !Encoder::Fast.available() {
        return;
    }
    let original = std::fs::read(&path).unwrap();
    let workplace = Workplace {
        folder: dir.path().join("work"),
        reserve: 0,
    };
    let queue = Queue::in_memory().unwrap();
    let recipe = Recipe {
        stream: 0,
        width: 2560,
        height: 1440,
        encoder: Encoder::Fast,
        quality: Quality::Higher,
        audio: Rule::Keep,
    };
    let entry = queue.add(&path, &recipe).unwrap();
    let outcome = queue::run(
        &queue,
        &workplace,
        &Progress::default(),
        &Controls::default(),
    );
    assert_eq!((outcome.done, outcome.failed.len()), (0, 0));
    let entry = queue.entry(entry.id).unwrap().unwrap();
    assert_eq!(entry.stage, Stage::Skipped);
    assert_eq!(entry.note.as_deref(), Some("Not smaller, left as it was"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(std::fs::read_dir(&workplace.folder).unwrap().count(), 0);
}

#[test]
fn a_paused_encode_waits_and_a_stopped_one_is_put_back() {
    use seer_core::job::Progress;
    use seer_core::queue::{self, Controls, Queue, Stage, Workplace};
    use seer_core::transcode::{Encoder, Quality, Recipe};
    use std::sync::atomic::Ordering;
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = sample(dir.path()) else {
        return;
    };
    if !Encoder::Fast.available() {
        return;
    }
    let original = std::fs::read(&path).unwrap();
    let workplace = Workplace {
        folder: dir.path().join("work"),
        reserve: 0,
    };
    let queue = Queue::in_memory().unwrap();
    let recipe = Recipe {
        stream: 0,
        width: 320,
        height: 180,
        encoder: Encoder::Fast,
        quality: Quality::Balanced,
        audio: Rule::Keep,
    };
    let entry = queue.add(&path, &recipe).unwrap();
    let progress = Progress::default();
    let controls = Controls::default();
    controls.pause.store(true, Ordering::Relaxed);

    let outcome = std::thread::scope(|scope| {
        let run = scope.spawn(|| queue::run(&queue, &workplace, &progress, &controls));
        // Held at its first report, the encode is still under way a
        // moment later, and written down as such.
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(!run.is_finished(), "a paused encode ran on");
        let now = queue.entry(entry.id).unwrap().unwrap();
        assert_eq!(now.stage, Stage::Encoding);
        assert!(now.staged && now.work.is_some());
        // Stopping ends a paused encode too.
        progress.cancel();
        run.join().unwrap()
    });
    assert!(outcome.cancelled);
    assert_eq!(outcome.done, 0);
    let entry = queue.entry(entry.id).unwrap().unwrap();
    assert_eq!(entry.stage, Stage::Waiting);
    assert_eq!(entry.work, None);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(std::fs::read_dir(&workplace.folder).unwrap().count(), 0);
}

/// A film with a lossless 5.1 track, a lossless 7.1 track and a lossy
/// stereo one.
fn surround_sample(dir: &Path) -> Option<PathBuf> {
    let out = dir.join("surround.mkv");
    let tone = |channels: usize, layout: &str| {
        let each: Vec<String> = (0..channels)
            .map(|channel| format!("0.2*sin({}*2*PI*t)", 220 * (channel + 1)))
            .collect();
        format!("aevalsrc={}:c={layout}:d=6:s=48000", each.join("|"))
    };
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25:duration=6",
        ])
        .args(["-f", "lavfi", "-i", &tone(6, "5.1")])
        .args(["-f", "lavfi", "-i", &tone(8, "7.1")])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6"])
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:a"])
        .args(["-c:v", "mpeg4", "-b:v", "800k"])
        .args(["-c:a:0", "flac", "-c:a:1", "pcm_s24le", "-c:a:2", "aac"])
        .args([
            "-metadata:s:a:0",
            "language=tam",
            "-metadata:s:a:0",
            "title=FLAC 5.1",
        ])
        .args([
            "-metadata:s:a:1",
            "language=eng",
            "-metadata:s:a:1",
            "title=Surround 7.1",
        ])
        .args(["-metadata:s:a:2", "title=Commentary"])
        .arg(&out)
        .status()
        .ok()?;
    status.success().then_some(out)
}

#[test]
fn lossless_audio_is_shrunk_as_the_rule_says() {
    use seer_core::transcode::{self, Encoder, Quality, Recipe};
    seer_core::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = surround_sample(dir.path()) else {
        return;
    };
    if !Encoder::Fast.available() {
        return;
    }
    let before = seer_core::probe::probe(&path).unwrap();
    let recipe = |audio| Recipe {
        stream: 0,
        width: 320,
        height: 180,
        encoder: Encoder::Fast,
        quality: Quality::Balanced,
        audio,
    };
    let sound = |info: &seer_core::probe::MediaInfo| -> Vec<(String, Option<u32>)> {
        info.streams_of(StreamKind::Audio)
            .map(|stream| (stream.codec.clone(), stream.channels))
            .collect()
    };

    // Shrink Lossless: the 5.1 track is converted, the 7.1 one is left.
    let out = dir.path().join("shrunk.mkv");
    let shrink = recipe(Rule::ShrinkLossless);
    transcode::encode(&path, &out, &shrink, &AtomicBool::new(false), |_| {}).unwrap();
    transcode::verify(&before, &out, &shrink).unwrap();
    let after = seer_core::probe::probe(&out).unwrap();
    assert_eq!(
        sound(&after),
        [
            ("eac3".to_owned(), Some(6)),
            ("pcm_s24le".to_owned(), Some(8)),
            ("aac".to_owned(), Some(1)),
        ]
    );

    // 7.1 to 5.1: both lossless tracks are, and the lossy one never is.
    let out = dir.path().join("folded.mkv");
    let fold = recipe(Rule::FoldSurround);
    transcode::encode(&path, &out, &fold, &AtomicBool::new(false), |_| {}).unwrap();
    transcode::verify(&before, &out, &fold).unwrap();
    // The check knows which tracks should have changed.
    assert!(transcode::verify(&before, &out, &shrink).is_err());
    let after = seer_core::probe::probe(&out).unwrap();
    assert_eq!(
        sound(&after),
        [
            ("eac3".to_owned(), Some(6)),
            ("eac3".to_owned(), Some(6)),
            ("aac".to_owned(), Some(1)),
        ]
    );
    assert!((after.duration - before.duration).abs() < 0.2);
    let tracks: Vec<_> = after.streams_of(StreamKind::Audio).collect();
    // The sound runs as long as it did, and keeps what was said of it
    // but for a title that named the old format.
    for track in &tracks[..2] {
        let length = track.duration.unwrap_or(after.duration);
        assert!((length - 6.).abs() < 0.2, "{length}");
    }
    assert_eq!(tracks[0].language.as_deref(), Some("tam"));
    assert_eq!(tracks[0].title, None);
    assert_eq!(tracks[1].language.as_deref(), Some("eng"));
    assert_eq!(tracks[1].title, None);
    assert_eq!(tracks[2].title.as_deref(), Some("Commentary"));
    assert!(out.metadata().unwrap().len() < path.metadata().unwrap().len());
}
