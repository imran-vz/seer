//! What re-encoding would do to a file, worked out before any of it is
//! done: the size its picture would be written at, about how big the file
//! would come out and how long that would take, and whether it is worth
//! doing at all.
//!
//! [`plan`] only proposes. The person ticks the files they want, and
//! [`Plan::recipe`] is what [`crate::transcode`] is then given. The
//! estimates are rough, from the picture's size and bit rate alone, and are
//! shown as estimates.
//!
//! [`Sound`] and [`picture_size`] are what a table of files is sorted and
//! filtered by.

use crate::audio;
use crate::format;
use crate::probe::{MediaInfo, Stream, StreamKind};
use crate::recommend;
use crate::transcode::{Encoder, Quality, Recipe};
use serde::{Deserialize, Serialize};

/// The largest size a picture is kept at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Resolution {
    /// The picture stays the size it is; only how it is coded changes.
    Keep,
    /// Inside 2560 × 1440.
    #[default]
    P1440,
    /// Inside 1920 × 1080.
    P1080,
}

impl Resolution {
    /// The box a picture is fitted inside. `None` leaves it as it is.
    fn bounds(self) -> Option<(u32, u32)> {
        match self {
            Resolution::Keep => None,
            Resolution::P1440 => Some((2560, 1440)),
            Resolution::P1080 => Some((1920, 1080)),
        }
    }
}

/// The rules Re-encode applies to every file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub resolution: Resolution,
    pub encoder: Encoder,
    pub quality: Quality,
    pub audio: audio::Rule,
}

/// The size a `width` × `height` picture is written at under `resolution`:
/// fitted inside its box with its shape kept, never enlarged, and even on
/// both sides as encoders require. A cropped film keeps its width ("4K" at
/// 3840 × 1608 becomes 2560 × 1072).
pub fn fit(width: u32, height: u32, resolution: Resolution) -> (u32, u32) {
    let even = |side: f64| ((side / 2.).round() as u32).max(1) * 2;
    let Some((max_width, max_height)) = resolution.bounds() else {
        return (even(f64::from(width)), even(f64::from(height)));
    };
    let scale = (f64::from(max_width) / f64::from(width))
        .min(f64::from(max_height) / f64::from(height))
        .min(1.);
    (
        even(f64::from(width) * scale),
        even(f64::from(height) * scale),
    )
}

/// Why a file is not proposed for re-encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// There is no picture in it.
    NoVideo,
    /// It is Dolby Vision, which a re-encode would lose.
    DolbyVision,
    /// Its picture needs Dolby Vision metadata the file has lost.
    DolbyVisionLost,
    /// Too little is known of it to say what it would gain.
    Unknown,
    /// The rules would save less than [`WORTH_SAVING`] of it.
    AlreadySmall,
}

impl Skip {
    pub fn label(self) -> &'static str {
        match self {
            Skip::NoVideo => "No video",
            Skip::DolbyVision => "Dolby Vision, skipped",
            Skip::DolbyVisionLost => "Dolby Vision data lost",
            Skip::Unknown => "Bit rate unknown",
            Skip::AlreadySmall => "Already small",
        }
    }

    /// Whether the person may tick the file all the same.
    pub fn can_override(self) -> bool {
        matches!(self, Skip::Unknown | Skip::AlreadySmall)
    }
}

/// About what a re-encode would come to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Estimate {
    /// The size of the new file.
    pub bytes: u64,
    /// How much smaller than the original that is.
    pub saved: u64,
    /// How long the encode would take.
    pub seconds: u64,
}

/// What Re-encode proposes for one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// What the encoder would be given. `None` when there is no picture
    /// to encode.
    pub recipe: Option<Recipe>,
    /// The size the picture is now.
    pub from: (u32, u32),
    /// How many lossless audio tracks would be shrunk.
    pub tracks: u32,
    pub estimate: Option<Estimate>,
    /// Set when the file starts unticked, with the reason.
    pub skip: Option<Skip>,
}

impl Plan {
    /// Whether the file starts ticked.
    pub fn proposed(&self) -> bool {
        self.recipe.is_some() && self.skip.is_none()
    }

    /// Whether the picture would be made smaller, not only coded again.
    pub fn resizes(&self) -> bool {
        self.recipe
            .is_some_and(|recipe| (recipe.width, recipe.height) != self.from)
    }
}

/// The least share of a file a re-encode must be expected to save for the
/// file to be proposed. Below it, the loss of quality buys too little.
pub const WORTH_SAVING: f64 = 0.25;

/// Bits per pixel per frame at which an encoder holds a picture at
/// Balanced quality: about 6 Mbps for HEVC and 3.3 Mbps for AV1 at 1440p
/// and 24 frames a second. A picture is never given more than this.
fn ceiling(encoder: Encoder) -> f64 {
    match encoder {
        Encoder::Fast => 0.068,
        Encoder::Smallest => 0.037,
    }
}

/// The share of the bits a picture needs once it is coded again at the
/// same size, when it was not rich in bits to begin with. Measured on one
/// 4K film at 6 Mbps; a starting point, not a law.
fn recoded(encoder: Encoder) -> f64 {
    match encoder {
        Encoder::Fast => 0.9,
        Encoder::Smallest => 0.5,
    }
}

fn quality_factor(quality: Quality) -> f64 {
    match quality {
        Quality::Smaller => 0.7,
        Quality::Balanced => 1.,
        Quality::Higher => 1.4,
    }
}

/// Frames a second an encoder gets through at 1440p from a 4K original,
/// measured on an M4 Mac mini. Decoding and resizing are included.
fn speed(encoder: Encoder) -> f64 {
    match encoder {
        Encoder::Fast => 45.,
        Encoder::Smallest => 17.,
    }
}

/// The frame rate assumed for a video that does not give its own.
pub(crate) const USUAL_FRAME_RATE: f64 = 24.;

/// Works out what `options` would do to the file `info` describes, which
/// is `size` bytes long.
pub fn plan(info: &MediaInfo, size: u64, options: &Options) -> Plan {
    let nothing = |skip| Plan {
        recipe: None,
        from: (0, 0),
        tracks: 0,
        estimate: None,
        skip: Some(skip),
    };
    let Some(video) = info
        .streams_of(StreamKind::Video)
        .find(|stream| !stream.flags.attached_picture)
    else {
        return nothing(Skip::NoVideo);
    };
    let (Some(width), Some(height)) = (video.width, video.height) else {
        return nothing(Skip::NoVideo);
    };
    let (to_width, to_height) = fit(width, height, options.resolution);
    let recipe = Recipe {
        stream: video.index,
        width: to_width,
        height: to_height,
        encoder: options.encoder,
        quality: options.quality,
        audio: options.audio,
    };
    // What the lossless tracks give up, where they say how big they are.
    let shrunk: Vec<(&Stream, audio::Target)> = info
        .streams_of(StreamKind::Audio)
        .filter_map(|stream| Some((stream, audio::target(stream, options.audio)?)))
        .collect();
    let sound_saved: u64 = shrunk
        .iter()
        .filter_map(|(stream, to)| {
            let spared = stream.bit_rate?.saturating_sub(to.bit_rate);
            Some((spared as f64 * info.duration / 8.) as u64)
        })
        .sum();
    let mut plan = Plan {
        recipe: Some(recipe),
        from: (width, height),
        tracks: shrunk.len() as u32,
        estimate: None,
        skip: None,
    };
    // Dolby Vision is never re-encoded; a record whose metadata is gone
    // is no Dolby Vision, unless its picture needed it.
    if let Some(dv) = video.dolby_vision.filter(|dv| dv.refusal().is_some()) {
        plan.skip = Some(match dv.metadata {
            true => Skip::DolbyVision,
            false => Skip::DolbyVisionLost,
        });
        return plan;
    }
    let Some(now) = video_bit_rate(info, video, size) else {
        plan.skip = Some(Skip::Unknown);
        return plan;
    };

    let frame_rate = video.frame_rate.unwrap_or(USUAL_FRAME_RATE);
    let pixels = f64::from(to_width) * f64::from(to_height);
    let kept = pixels / (f64::from(width) * f64::from(height));
    let quality = quality_factor(options.quality);
    // What the picture's own bits come to at the new size, and the most
    // the encoder would spend on a picture of that size: whichever is less.
    // Bits fall more slowly than pixels do.
    let carried = now as f64 * kept.powf(0.75) * recoded(options.encoder) * quality;
    let most = pixels * frame_rate * ceiling(options.encoder) * quality;
    let after = carried.min(most).min(now as f64);

    let video_now = (now as f64 * info.duration / 8.) as u64;
    let video_after = (after * info.duration / 8.) as u64;
    let saved = (video_now.saturating_sub(video_after) + sound_saved).min(size);
    plan.estimate = Some(Estimate {
        bytes: size - saved,
        saved,
        seconds: seconds(info.duration * frame_rate, pixels, options.encoder),
    });
    if (saved as f64) < size as f64 * WORTH_SAVING {
        plan.skip = Some(Skip::AlreadySmall);
    }
    plan
}

/// About how long encoding `frames` frames at `pixels` a frame takes.
/// A larger picture is slower to encode, a little less than in step.
fn seconds(frames: f64, pixels: f64, encoder: Encoder) -> u64 {
    let reference = 2560. * 1440.;
    (frames / (speed(encoder) * (reference / pixels).powf(0.7))) as u64
}

/// About how long encoding the file `info` describes as `recipe` says
/// takes: the estimate [`plan`] gives, for a file already queued. `None`
/// when the stream it encodes is not there.
pub fn encode_seconds(info: &MediaInfo, recipe: &Recipe) -> Option<u64> {
    let video = info.streams.iter().find(|s| s.index == recipe.stream)?;
    let frame_rate = video.frame_rate.unwrap_or(USUAL_FRAME_RATE);
    let pixels = f64::from(recipe.width) * f64::from(recipe.height);
    Some(seconds(info.duration * frame_rate, pixels, recipe.encoder))
}

/// Bits a second of `video`: what the file says, or else what is left of
/// the file once the streams that do say are taken out.
fn video_bit_rate(info: &MediaInfo, video: &Stream, size: u64) -> Option<u64> {
    if let Some(rate) = video.bit_rate.filter(|rate| *rate > 0) {
        return Some(rate);
    }
    if info.duration <= 0. || size == 0 {
        return None;
    }
    let whole = (size as f64 * 8. / info.duration) as u64;
    let others: u64 = info
        .streams
        .iter()
        .filter(|stream| stream.index != video.index)
        .filter_map(|stream| stream.bit_rate)
        .sum();
    Some(whole.saturating_sub(others)).filter(|rate| *rate > 0)
}

/// The number of pixels in a file's picture, for sorting by resolution:
/// "4K" above "1440p" above "1080p", and a cropped 4K film among its own.
pub fn picture_size(info: &MediaInfo) -> u64 {
    info.streams_of(StreamKind::Video)
        .filter(|stream| !stream.flags.attached_picture)
        .map(|stream| u64::from(stream.width.unwrap_or(0)) * u64::from(stream.height.unwrap_or(0)))
        .max()
        .unwrap_or(0)
}

/// A file's sound at its best, for sorting and filtering: the ordering
/// puts lossless above lossy, then more channels, then a higher bit rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Sound {
    pub lossless: bool,
    pub channels: u32,
    pub bit_rate: u64,
}

impl Sound {
    /// The best of a file's audio tracks. All zero for a file with none.
    pub fn of(info: &MediaInfo) -> Sound {
        info.streams_of(StreamKind::Audio)
            .map(|stream| Sound {
                lossless: recommend::is_lossless(stream),
                channels: stream.channels.unwrap_or(0),
                bit_rate: stream.bit_rate.unwrap_or(0),
            })
            .max()
            .unwrap_or_default()
    }
}

/// The audio formats in a file, as they are filtered by: each codec once,
/// in stream order, DTS-HD Master Audio told from plain DTS ("dts-hd").
pub fn audio_formats(info: &MediaInfo) -> Vec<&str> {
    let mut formats: Vec<&str> = Vec::new();
    for stream in info.streams_of(StreamKind::Audio) {
        let format = match stream.codec.as_str() {
            "dts" if recommend::is_lossless(stream) => "dts-hd",
            codec if codec.starts_with("pcm_") => "pcm",
            codec => codec,
        };
        if !formats.contains(&format) {
            formats.push(format);
        }
    }
    formats
}

/// A file's audio tracks as a table lists them: each kind once, in stream
/// order, the lossless flavour of DTS named for what it is. "7.1 DTS-HD
/// MA", "5.1 AC-3".
pub fn audio_labels(info: &MediaInfo) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for stream in info.streams_of(StreamKind::Audio) {
        let label = match stream.codec.as_str() {
            "dts" if recommend::is_lossless(stream) => match stream.channels {
                Some(count) => format!("{} DTS-HD MA", format::channels(count)),
                None => "DTS-HD MA".to_owned(),
            },
            codec => format::audio_name(codec, stream.channels),
        };
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels
}

/// A file's picture in a few words, without its size: "HEVC 10-bit HDR",
/// "H.264", "HEVC 10-bit Dolby Vision 8.1". A Dolby Vision record whose
/// metadata is gone is not counted. `None` for a file with none.
pub fn video_label(info: &MediaInfo) -> Option<String> {
    let video = info
        .streams_of(StreamKind::Video)
        .find(|stream| !stream.flags.attached_picture)?;
    let mut label = format::codec(&video.codec);
    if let Some(depth) = video.bit_depth.filter(|depth| *depth > 8) {
        label = format!("{label} {depth}-bit");
    }
    let range = match video.dolby_vision {
        Some(dv) if dv.metadata => Some(format!("Dolby Vision {}", dv.name())),
        _ => video.dynamic_range().map(str::to_owned),
    };
    if let Some(range) = range {
        label = format!("{label} {range}");
    }
    Some(label)
}

/// The channel counts of a file's audio tracks, largest first, each once.
pub fn channel_counts(info: &MediaInfo) -> Vec<u32> {
    let mut counts: Vec<u32> = info
        .streams_of(StreamKind::Audio)
        .filter_map(|stream| stream.channels)
        .collect();
    counts.sort_unstable_by(|a, b| b.cmp(a));
    counts.dedup();
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::DolbyVision;

    const GB: u64 = 1_000_000_000;

    fn video(width: u32, height: u32, bit_rate: u64) -> Stream {
        Stream {
            width: Some(width),
            height: Some(height),
            frame_rate: Some(24.),
            bit_rate: Some(bit_rate),
            ..Stream::new(0, StreamKind::Video, "hevc")
        }
    }

    fn audio(index: usize, codec: &str, channels: u32, bit_rate: u64) -> Stream {
        Stream {
            channels: Some(channels),
            bit_rate: Some(bit_rate),
            ..Stream::new(index, StreamKind::Audio, codec)
        }
    }

    /// A two-hour film.
    fn film(streams: Vec<Stream>) -> MediaInfo {
        MediaInfo {
            container: "matroska".into(),
            container_description: String::new(),
            duration: 7200.,
            bit_rate: 0,
            tags: Vec::new(),
            streams,
            chapters: Vec::new(),
        }
    }

    #[test]
    fn a_picture_is_fitted_inside_its_box_and_never_enlarged() {
        assert_eq!(fit(3840, 2160, Resolution::P1440), (2560, 1440));
        assert_eq!(fit(3840, 2160, Resolution::P1080), (1920, 1080));
        // A cropped film is as wide as the box and less tall.
        assert_eq!(fit(3840, 1608, Resolution::P1440), (2560, 1072));
        assert_eq!(fit(3840, 1604, Resolution::P1440), (2560, 1070));
        // A tall one is bounded by its height.
        assert_eq!(fit(2880, 2160, Resolution::P1440), (1920, 1440));
        assert_eq!(fit(1920, 1080, Resolution::P1440), (1920, 1080));
        assert_eq!(fit(3840, 2160, Resolution::Keep), (3840, 2160));
        // Odd sides are made even.
        assert_eq!(fit(853, 479, Resolution::Keep), (854, 480));
    }

    #[test]
    fn a_rich_4k_film_is_proposed_and_saves_most_of_itself() {
        // 25 Mbps of video for two hours is 22.5 GB.
        let info = film(vec![
            video(3840, 2160, 25_000_000),
            audio(1, "eac3", 6, 640_000),
        ]);
        let plan = plan(&info, 23 * GB, &Options::default());
        assert!(plan.proposed());
        assert!(plan.resizes());
        let recipe = plan.recipe.unwrap();
        assert_eq!((recipe.width, recipe.height), (2560, 1440));
        let estimate = plan.estimate.unwrap();
        // Held to the ceiling: about 6 Mbps, 5.4 GB of video.
        assert!(estimate.saved > 16 * GB, "{estimate:?}");
        assert_eq!(estimate.bytes + estimate.saved, 23 * GB);
        // About two hours on the hardware encoder; longer in software.
        assert!((3000..5000).contains(&estimate.seconds), "{estimate:?}");
        let slow = super::plan(
            &info,
            23 * GB,
            &Options {
                encoder: Encoder::Smallest,
                ..Options::default()
            },
        );
        let slow = slow.estimate.unwrap();
        assert!(slow.seconds > estimate.seconds * 2);
        assert!(slow.saved > estimate.saved);
    }

    #[test]
    fn a_lean_file_kept_at_its_size_is_already_small() {
        let info = film(vec![video(1920, 1080, 3_000_000)]);
        let options = Options {
            resolution: Resolution::P1440,
            ..Options::default()
        };
        let plan = plan(&info, 3 * GB, &options);
        assert!(!plan.resizes());
        assert_eq!(plan.skip, Some(Skip::AlreadySmall));
        assert!(!plan.proposed());
        assert!(Skip::AlreadySmall.can_override());
        // The estimate is still shown.
        assert!(plan.estimate.is_some());
    }

    #[test]
    fn quality_moves_the_estimate() {
        let info = film(vec![video(3840, 2160, 25_000_000)]);
        let saved = |quality| {
            let options = Options {
                quality,
                ..Options::default()
            };
            plan(&info, 23 * GB, &options).estimate.unwrap().saved
        };
        assert!(saved(Quality::Smaller) > saved(Quality::Balanced));
        assert!(saved(Quality::Balanced) > saved(Quality::Higher));
    }

    #[test]
    fn dolby_vision_and_files_without_a_picture_are_left_out() {
        let vision = |profile, compatibility, metadata| {
            let mut dolby = video(3840, 2160, 25_000_000);
            dolby.dolby_vision = Some(DolbyVision {
                profile,
                level: 6,
                compatibility,
                enhancement: false,
                metadata,
            });
            film(vec![dolby])
        };
        let smallest = Options {
            encoder: Encoder::Smallest,
            ..Options::default()
        };
        // Dolby Vision is left as it is, whatever the encoder and profile.
        for options in [Options::default(), smallest] {
            for (profile, compatibility) in [(5, 0), (7, 6), (8, 1)] {
                let plan = super::plan(&vision(profile, compatibility, true), 23 * GB, &options);
                assert_eq!(plan.skip, Some(Skip::DolbyVision));
            }
        }
        assert!(!Skip::DolbyVision.can_override());
        // Profile 5 whose metadata is gone can't be put right by anything.
        let plan = super::plan(&vision(5, 0, false), 23 * GB, &smallest);
        assert_eq!(plan.skip, Some(Skip::DolbyVisionLost));
        assert!(!Skip::DolbyVisionLost.can_override());
        // A record over an HDR10 picture, its metadata gone, loses nothing.
        let plan = super::plan(&vision(8, 1, false), 23 * GB, &Options::default());
        assert_eq!(plan.skip, None);

        let song = film(vec![audio(0, "flac", 2, 900_000)]);
        let plan = super::plan(&song, GB, &Options::default());
        assert_eq!(plan.skip, Some(Skip::NoVideo));
        assert_eq!(plan.recipe, None);

        // Cover art is not a picture to encode.
        let mut cover = video(600, 600, 0);
        cover.flags.attached_picture = true;
        let plan = super::plan(&film(vec![cover]), GB, &Options::default());
        assert_eq!(plan.skip, Some(Skip::NoVideo));
    }

    #[test]
    fn a_video_that_gives_no_bit_rate_is_measured_from_the_file() {
        let mut silent = video(3840, 2160, 0);
        silent.bit_rate = None;
        // 23 GB over two hours is 25.6 Mbps, less 640 kbps of sound.
        let info = film(vec![silent.clone(), audio(1, "eac3", 6, 640_000)]);
        assert_eq!(video_bit_rate(&info, &silent, 23 * GB), Some(24_915_555));
        assert!(plan(&info, 23 * GB, &Options::default()).proposed());
        // Nothing to go on.
        let plan = plan(&info, 0, &Options::default());
        assert_eq!(plan.skip, Some(Skip::Unknown));
    }

    #[test]
    fn files_sort_by_picture_and_by_their_best_sound() {
        let uhd = film(vec![video(3840, 1608, 1), audio(1, "aac", 6, 384_000)]);
        let hd = film(vec![video(1920, 1080, 1), audio(1, "ac3", 6, 640_000)]);
        assert!(picture_size(&uhd) > picture_size(&hd));

        let mut master = audio(1, "dts", 8, 4_000_000);
        master.profile = Some("DTS-HD MA".into());
        let rich = film(vec![
            video(1920, 1080, 1),
            master,
            audio(2, "ac3", 6, 640_000),
        ]);
        let flac = film(vec![audio(0, "flac", 2, 900_000)]);
        // Lossless first, then channels, then bit rate.
        assert!(Sound::of(&rich) > Sound::of(&flac));
        assert!(Sound::of(&flac) > Sound::of(&hd));
        assert!(Sound::of(&hd) > Sound::of(&uhd));
        assert_eq!(Sound::of(&film(vec![video(1, 1, 1)])), Sound::default());

        assert_eq!(audio_labels(&rich), ["7.1 DTS-HD MA", "5.1 AC-3"]);
        let mut hdr = video(3840, 2160, 1);
        hdr.bit_depth = Some(10);
        hdr.color_transfer = Some("smpte2084".into());
        assert_eq!(
            video_label(&film(vec![hdr.clone()])).unwrap(),
            "HEVC 10-bit HDR"
        );
        let mut dv = DolbyVision {
            profile: 8,
            level: 6,
            compatibility: 1,
            enhancement: false,
            metadata: true,
        };
        hdr.dolby_vision = Some(dv);
        assert_eq!(
            video_label(&film(vec![hdr.clone()])).unwrap(),
            "HEVC 10-bit Dolby Vision 8.1"
        );
        dv.metadata = false;
        hdr.dolby_vision = Some(dv);
        assert_eq!(video_label(&film(vec![hdr])).unwrap(), "HEVC 10-bit HDR");
        assert_eq!(video_label(&flac), None);
        assert_eq!(audio_formats(&rich), ["dts-hd", "ac3"]);
        assert_eq!(channel_counts(&rich), [8, 6]);
        let plain = film(vec![
            audio(0, "dts", 6, 1_500_000),
            audio(1, "pcm_s16le", 2, 1),
        ]);
        assert_eq!(audio_formats(&plain), ["dts", "pcm"]);
    }

    #[test]
    fn shrinking_lossless_audio_adds_to_what_is_saved() {
        let streams = vec![
            video(3840, 2160, 20_000_000),
            audio(1, "truehd", 6, 4_000_000),
            audio(2, "truehd", 8, 5_000_000),
            audio(3, "ac3", 6, 640_000),
        ];
        let info = film(streams);
        let size = 27 * GB;
        let kept = plan(&info, size, &Options::default());
        assert_eq!(kept.tracks, 0);
        let shrunk = plan(
            &info,
            size,
            &Options {
                audio: audio::Rule::ShrinkLossless,
                ..Options::default()
            },
        );
        assert_eq!(shrunk.tracks, 1);
        assert_eq!(shrunk.recipe.unwrap().audio, audio::Rule::ShrinkLossless);
        // Two hours of 4 Mbps down to 640 kbps: about 3 GB.
        let more = shrunk.estimate.unwrap().saved - kept.estimate.unwrap().saved;
        assert_eq!(more, (4_000_000 - 640_000) * 7200 / 8);
        let folded = plan(
            &info,
            size,
            &Options {
                audio: audio::Rule::FoldSurround,
                ..Options::default()
            },
        );
        assert_eq!(folded.tracks, 2);
        assert!(folded.estimate.unwrap().saved > shrunk.estimate.unwrap().saved);
    }
}
