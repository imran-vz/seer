//! Re-encodes a file's video to make it smaller. Every other stream is
//! copied as it is, with the file's tags, chapters and dispositions,
//! but for the lossless audio tracks a recipe asks to have shrunk
//! ([`crate::audio`]).
//!
//! The picture is decoded, resized and encoded in-process: HEVC on the
//! Mac's hardware (VideoToolbox) or AV1 in software (SVT-AV1), always
//! 10-bit. HDR10 and HLG keep their transfer, primaries and mastering
//! metadata. Dolby Vision is refused: neither encoder can carry its
//! metadata, so the new file would lose it. A file that keeps only the
//! Dolby Vision record, its metadata already gone, is encoded as the
//! picture it is, when that picture stands on its own.
//!
//! An encode that grows to the size of its original is stopped
//! ([`NotSmaller`]), so the output never needs more room than the original
//! takes.
//!
//! On a thread lowered by [`crate::priority::run_low`], the threads the
//! decoder, the resizer and the encoder start are lowered with it.

use crate::audio::{self, Track};
use crate::bitrate::Cancelled;
use crate::priority;
use crate::probe::{self, MediaInfo, StreamKind};
use crate::remux::{self, Passage};
use anyhow::{Context, Result, bail};
use ff::ffi;
use ff::format::Pixel;
use ff::format::stream::Disposition;
use ff::media::Type;
use ffmpeg_the_third as ff;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// What encodes the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Encoder {
    /// HEVC on the Mac's hardware: quick, and plays everywhere HEVC does.
    #[default]
    Fast,
    /// AV1 in software: about half the size, at about a third of the speed.
    Smallest,
}

/// How much of the picture's detail is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Quality {
    Smaller,
    #[default]
    Balanced,
    Higher,
}

impl Encoder {
    /// The codec it writes, as FFmpeg names it.
    pub fn codec(self) -> &'static str {
        match self {
            Encoder::Fast => "hevc",
            Encoder::Smallest => "av1",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Encoder::Fast => "hevc_videotoolbox",
            Encoder::Smallest => "libsvtav1",
        }
    }

    fn pixel(self) -> Pixel {
        match self {
            Encoder::Fast => Pixel::P010LE,
            Encoder::Smallest => Pixel::YUV420P10LE,
        }
    }

    /// Whether the FFmpeg in use can encode with it.
    pub fn available(self) -> bool {
        ff::encoder::find_by_name(self.name()).is_some()
    }
}

/// VideoToolbox's constant quality, 1 to 100, higher is better.
fn hardware_quality(quality: Quality) -> i32 {
    match quality {
        Quality::Smaller => 50,
        Quality::Balanced => 60,
        Quality::Higher => 70,
    }
}

/// SVT-AV1's constant rate factor, lower is better.
fn software_quality(quality: Quality) -> &'static str {
    match quality {
        Quality::Smaller => "32",
        Quality::Balanced => "28",
        Quality::Higher => "24",
    }
}

/// SVT-AV1's speed, 0 to 13: the slowest that still beats real time for
/// 1080p on a recent Mac.
const SOFTWARE_PRESET: &str = "6";

/// The most seconds between VideoToolbox's key frames. Left to FFmpeg's
/// default it puts one every 12 frames, half a second, which on 1080p
/// television cost about a fifth of the file for no gain in the picture.
/// SVT-AV1 chooses its own spacing, about this long, and is left to it.
///
/// B-frames stay off: on the same episodes they made Balanced files
/// larger and Higher ones smaller, by a few percent either way.
const KEY_FRAME_SECONDS: f64 = 5.;

/// The most frames between key frames for a video at `rate` frames a
/// second, or at [`crate::reencode::USUAL_FRAME_RATE`] when it gives none.
fn key_frame_interval(rate: Option<f64>) -> u32 {
    let rate = rate
        .filter(|rate| rate.is_finite() && *rate > 0.)
        .unwrap_or(crate::reencode::USUAL_FRAME_RATE);
    (rate * KEY_FRAME_SECONDS).round().max(1.) as u32
}

/// One file's re-encode: which stream, to what size, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipe {
    /// Index of the video stream to encode.
    pub stream: usize,
    /// The size the picture is written at.
    pub width: u32,
    pub height: u32,
    pub encoder: Encoder,
    pub quality: Quality,
    /// What becomes of the lossless audio tracks.
    #[serde(default)]
    pub audio: audio::Rule,
}

/// Raised when the new file reaches the size of its original: there is
/// nothing to gain, and it is removed.
#[derive(Debug)]
pub struct NotSmaller;

impl std::fmt::Display for NotSmaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the new file would not be smaller")
    }
}
impl std::error::Error for NotSmaller {}

/// Writes `input` to `output` with its video encoded as `recipe` says.
/// `progress` receives a fraction from 0 to 1. On failure, on
/// cancellation and when the output would not be smaller, the partial
/// output is deleted.
pub fn encode(
    input: &Path,
    output: &Path,
    recipe: &Recipe,
    cancel: &AtomicBool,
    progress: impl FnMut(f32),
) -> Result<()> {
    let result = run(input, output, recipe, cancel, progress);
    if result.is_err() {
        std::fs::remove_file(output).ok();
    }
    result
}

/// Frames between looks at the stop flag and at the output's size.
const CHECK_EVERY: u64 = 24;

fn run(
    input: &Path,
    output: &Path,
    recipe: &Recipe,
    cancel: &AtomicBool,
    mut progress: impl FnMut(f32),
) -> Result<()> {
    if recipe.width < 2 || recipe.height < 2 {
        bail!("the picture would be empty");
    }
    let limit = std::fs::metadata(input)
        .with_context(|| format!("could not read {}", input.display()))?
        .len();
    let mut source =
        ff::format::input(input).with_context(|| format!("could not read {}", input.display()))?;
    let mut target = ff::format::output(output)
        .with_context(|| format!("could not create {}", output.display()))?;
    let duration = probe::seconds(source.duration());
    // SAFETY: reading a plain field of the open format context.
    let start = probe::seconds(unsafe { (*source.as_ptr()).start_time });

    let video = source
        .stream(recipe.stream)
        .context("the video stream is no longer there")?;
    if video.parameters().medium() != Type::Video
        || video.disposition().contains(Disposition::ATTACHED_PIC)
    {
        bail!("stream {} is not a video", recipe.stream);
    }
    if let Some(mut dv) = probe::dolby_vision_record(&video) {
        // Whether the metadata is there is in the packets, which a second
        // look at the file reads, leaving this one at its start.
        let mut look = ff::format::input(input)
            .with_context(|| format!("could not read {}", input.display()))?;
        dv.metadata = probe::carries_metadata(&mut look, recipe.stream);
        if let Some(reason) = dv.refusal() {
            bail!("{reason}");
        }
    }
    // HDR10 that says its mastering display only in the picture (as most
    // streamed files do) has it said in the new file's container, where
    // the hardware encoder would otherwise leave it out.
    let hdr = match pq(&video) {
        true => frame_hdr(input, recipe.stream, &video),
        false => Vec::new(),
    };
    let from = video.time_base();
    let mut decoder = ff::codec::context::Context::from_parameters(video.parameters())?;
    decoder.set_threading(ff::codec::threading::Config::kind(
        ff::codec::threading::Type::Frame,
    ));
    // Opening a decoder or an encoder starts its threads.
    let mut decoder = priority::starting(|| decoder.decoder().video())?;

    // SAFETY: `target` is open and its output format outlives it.
    let global_header =
        unsafe { (*(*target.as_ptr()).oformat).flags } & ffi::AVFMT_GLOBALHEADER != 0;
    let mut encoder = priority::starting(|| open_encoder(&video, recipe, global_header))?;

    // The audio tracks the recipe has shrunk, by the index of their stream.
    let described = match recipe.audio {
        audio::Rule::Keep => None,
        _ => Some(probe::probe(input).context("could not read the file’s streams")?),
    };
    let mut tracks: Vec<Option<Track>> = Vec::new();
    // Output index for each input stream, in the order they came.
    let mut mapping: Vec<usize> = Vec::new();
    for stream in source.streams() {
        let shrunk = described
            .as_ref()
            .and_then(|info| info.streams.get(stream.index()))
            .and_then(|described| audio::target(described, recipe.audio));
        let mut track = None;
        if stream.index() == recipe.stream {
            encoded_stream(&mut target, &stream, &encoder, &hdr)?;
        } else if let Some(to) = shrunk {
            let mut opened = Track::open(&stream, to, global_header)?;
            opened.add_stream(&mut target, &stream)?;
            track = Some(opened);
        } else {
            remux::clone_stream(&mut target, &stream)?;
        }
        tracks.push(track);
        mapping.push(stream.index());
    }
    remux::carry_over(&source, &mut target)?;
    target
        .write_header()
        .context("could not write the output header")?;
    let mut passage = Passage::new(&target);
    let to = passage.time_base(recipe.stream);
    for (index, track) in tracks.iter_mut().enumerate() {
        if let Some(track) = track {
            track.set_time_base(passage.time_base(index));
        }
    }

    let mut scaler = Scaler::new()?;
    let mut picture = Picture {
        recipe: *recipe,
        last_pts: None,
        frames: 0,
    };
    let mut frame = ff::frame::Video::empty();
    let mut last_report = -1.0f32;
    // One frame: resized, encoded, and whatever the encoder has ready
    // written. Stops when asked to, and when there is nothing to gain.
    let mut take = |frame: &ff::frame::Video,
                    encoder: &mut ff::encoder::video::Encoder,
                    target: &mut ff::format::context::Output|
     -> Result<()> {
        // Resizing the first frame starts the resizer's threads.
        let scaled = match picture.frames {
            0 => priority::starting(|| picture.prepare(&mut scaler, frame))?,
            _ => picture.prepare(&mut scaler, frame)?,
        };
        encoder
            .send_frame(&scaled)
            .context("could not encode a frame")?;
        drain(encoder, target, recipe.stream, from, to)?;
        if picture.frames.is_multiple_of(CHECK_EVERY) {
            if cancel.load(Ordering::Relaxed) {
                bail!(Cancelled);
            }
            if std::fs::metadata(output).is_ok_and(|meta| meta.len() >= limit) {
                bail!(NotSmaller);
            }
            if let (true, Some(pts)) = (duration > 0., scaled.pts()) {
                let at = pts as f64 * f64::from(from) - start;
                let fraction = (at / duration).clamp(0., 1.) as f32;
                // Said about once a second, which is also how often the
                // caller gets to hold the encode up (a pause).
                if fraction > last_report {
                    last_report = fraction;
                    progress(fraction);
                }
            }
        }
        Ok(())
    };

    for item in source.packets() {
        let (stream, packet) = item.context("could not read a packet")?;
        if stream.index() != recipe.stream {
            match &mut tracks[stream.index()] {
                Some(track) => track.take(&packet, &mut target)?,
                None => {
                    let index = mapping[stream.index()];
                    passage.write(packet, stream.time_base(), index, &mut target)?;
                }
            }
            continue;
        }
        // A damaged packet is skipped; the next one may be fine.
        if decoder.send_packet(&packet).is_err() {
            continue;
        }
        while decoder.receive_frame(&mut frame).is_ok() {
            take(&frame, &mut encoder, &mut target)?;
        }
    }
    // The decoder, then the encoder, may still hold the last frames.
    decoder.send_eof().ok();
    while decoder.receive_frame(&mut frame).is_ok() {
        take(&frame, &mut encoder, &mut target)?;
    }
    if cancel.load(Ordering::Relaxed) {
        bail!(Cancelled);
    }
    encoder.send_eof().context("could not finish encoding")?;
    drain(&mut encoder, &mut target, recipe.stream, from, to)?;
    for track in tracks.iter_mut().flatten() {
        track.finish(&mut target)?;
    }
    target
        .write_trailer()
        .context("could not finish the output")?;
    drop(target);
    if std::fs::metadata(output).is_ok_and(|meta| meta.len() >= limit) {
        bail!(NotSmaller);
    }
    progress(1.0);
    Ok(())
}

/// An encoder for `recipe`, ready for frames timed as `video` is, that
/// says of the picture what `video` says: its colours and pixel shape.
fn open_encoder(
    video: &ff::Stream,
    recipe: &Recipe,
    global_header: bool,
) -> Result<ff::encoder::video::Encoder> {
    let kind = recipe.encoder;
    let codec = ff::encoder::find_by_name(kind.name()).with_context(|| {
        format!(
            "this FFmpeg has no {} encoder ({})",
            crate::format::codec(kind.codec()),
            kind.name()
        )
    })?;
    let mut encoder = ff::codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()?;
    encoder.set_width(recipe.width);
    encoder.set_height(recipe.height);
    encoder.set_format(kind.pixel());
    // Frames keep the times they were read with, so a file whose frames
    // are unevenly spaced stays in step with its sound.
    encoder.set_time_base(video.time_base());
    let rate = video.avg_frame_rate();
    let known = rate.numerator() > 0 && rate.denominator() > 0;
    if known {
        encoder.set_frame_rate(Some(rate));
    }
    if kind == Encoder::Fast {
        encoder.set_gop(key_frame_interval(known.then(|| f64::from(rate))));
    }
    let mut options = ff::Dictionary::new();
    // SAFETY: the stream's parameters are valid while `video` is; the
    // encoder context is ours and not yet open.
    unsafe {
        let from = &*video.parameters().as_ptr();
        let to = &mut *encoder.as_mut_ptr();
        to.color_range = from.color_range;
        to.color_primaries = from.color_primaries;
        to.color_trc = from.color_trc;
        to.colorspace = from.color_space;
        to.chroma_sample_location = from.chroma_location;
        to.sample_aspect_ratio = from.sample_aspect_ratio;
        if global_header {
            to.flags |= ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
        }
        match kind {
            Encoder::Fast => {
                to.flags |= ffi::AV_CODEC_FLAG_QSCALE as i32;
                to.global_quality = hardware_quality(recipe.quality) * ffi::FF_QP2LAMBDA;
                options.set("profile", "main10");
            }
            Encoder::Smallest => {
                options.set("crf", software_quality(recipe.quality));
                options.set("preset", SOFTWARE_PRESET);
            }
        }
    }
    encoder
        .open_with(options)
        .with_context(|| format!("could not start the {} encoder", kind.name()))
}

/// Adds to `target` the stream the encoder writes, in place of `stream`:
/// the encoder's parameters, `stream`'s tags and dispositions, and the
/// HDR metadata the container keeps beside the picture, or else what the
/// picture said of it (`hdr`).
fn encoded_stream(
    target: &mut ff::format::context::Output,
    stream: &ff::Stream,
    encoder: &ff::encoder::video::Encoder,
    hdr: &[(ffi::AVPacketSideDataType, Vec<u8>)],
) -> Result<()> {
    // Sizes and rates the original was tagged with, which no longer hold.
    let stale: Vec<std::ffi::CString> = stream
        .metadata()
        .iter()
        .filter(|(key, _)| is_statistic(key))
        .filter_map(|(key, _)| std::ffi::CString::new(key).ok())
        .collect();
    // SAFETY: both contexts are open and outlive these pointers; the new
    // stream is owned by `target`. Side data is copied, not shared.
    unsafe {
        let from = stream.as_ptr();
        let to = ffi::avformat_new_stream(target.as_mut_ptr(), std::ptr::null());
        if to.is_null() {
            bail!("could not add a stream to the output");
        }
        if ffi::avcodec_parameters_from_context((*to).codecpar, encoder.as_ptr()) < 0 {
            bail!("could not describe the encoded video");
        }
        (*(*to).codecpar).codec_tag = 0;
        (*to).time_base = (*from).time_base;
        (*to).avg_frame_rate = (*from).avg_frame_rate;
        (*to).sample_aspect_ratio = (*from).sample_aspect_ratio;
        (*to).disposition = (*from).disposition;
        ffi::av_dict_copy(&mut (*to).metadata, (*from).metadata, 0);
        for key in &stale {
            ffi::av_dict_set(&mut (*to).metadata, key.as_ptr(), std::ptr::null(), 0);
        }

        let par = &*(*from).codecpar;
        let out = &mut *(*to).codecpar;
        copy_side_data(
            par.coded_side_data,
            par.nb_coded_side_data,
            &mut out.coded_side_data,
            &mut out.nb_coded_side_data,
            |kind| {
                kind == ffi::AVPacketSideDataType::MASTERING_DISPLAY_METADATA
                    || kind == ffi::AVPacketSideDataType::CONTENT_LIGHT_LEVEL
            },
        )?;
        for (kind, data) in hdr {
            if side_data_of(out.coded_side_data, out.nb_coded_side_data, *kind) {
                continue;
            }
            let copy = ffi::av_packet_side_data_new(
                &mut out.coded_side_data,
                &mut out.nb_coded_side_data,
                *kind,
                data.len(),
                0,
            );
            if copy.is_null() {
                bail!("could not keep the HDR metadata");
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), (*copy).data, data.len());
        }
    }
    Ok(())
}

/// Whether `video` is HDR10-style: a picture on the PQ curve.
fn pq(video: &ff::Stream) -> bool {
    video.parameters().color_transfer_characteristic()
        == ff::color::TransferCharacteristic::SMPTE2084
}

/// Whether the side data array `data`, `count` long, holds an entry of
/// `kind`.
///
/// # Safety
///
/// `data` holds `count` valid entries, or is null.
unsafe fn side_data_of(
    data: *const ffi::AVPacketSideData,
    count: i32,
    kind: ffi::AVPacketSideDataType,
) -> bool {
    // SAFETY: as the caller promises.
    !data.is_null()
        && count > 0
        && unsafe { std::slice::from_raw_parts(data, count as usize) }
            .iter()
            .any(|entry| entry.type_ == kind)
}

/// Packets read, of every stream, looking for the first frame of a
/// picture's HDR metadata.
const HDR_PACKETS: usize = 256;

/// The mastering display and content light level the first frame of
/// stream `index` of `input` carries, where `video`'s container doesn't
/// already say them: each as the packet side data it becomes. Empty when
/// there is nothing to add or the frame can't be read; the encode goes on
/// without.
fn frame_hdr(
    input: &Path,
    index: usize,
    video: &ff::Stream,
) -> Vec<(ffi::AVPacketSideDataType, Vec<u8>)> {
    use ffi::AVFrameSideDataType as F;
    use ffi::AVPacketSideDataType as P;
    // SAFETY: the parameters are valid for the life of `video`.
    let wanted: Vec<(F, P)> = [
        (F::MASTERING_DISPLAY_METADATA, P::MASTERING_DISPLAY_METADATA),
        (F::CONTENT_LIGHT_LEVEL, P::CONTENT_LIGHT_LEVEL),
    ]
    .into_iter()
    .filter(|(_, kind)| unsafe {
        let params = &*video.parameters().as_ptr();
        !side_data_of(params.coded_side_data, params.nb_coded_side_data, *kind)
    })
    .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let first = || -> Result<Option<ff::frame::Video>> {
        let mut look = ff::format::input(input)?;
        let stream = look.stream(index).context("no such stream")?;
        let mut decoder = ff::codec::context::Context::from_parameters(stream.parameters())?
            .decoder()
            .video()?;
        let mut frame = ff::frame::Video::empty();
        for (stream, packet) in look.packets().take(HDR_PACKETS).flatten() {
            if stream.index() != index || decoder.send_packet(&packet).is_err() {
                continue;
            }
            if decoder.receive_frame(&mut frame).is_ok() {
                return Ok(Some(frame));
            }
        }
        Ok(None)
    };
    let Ok(Some(frame)) = first() else {
        return Vec::new();
    };
    wanted
        .into_iter()
        .filter_map(|(from, to)| {
            // SAFETY: the frame is valid, and side data it holds is as
            // long as its size says. The two kinds are laid out the same
            // way in a frame as in a packet.
            unsafe {
                let side = ffi::av_frame_get_side_data(frame.as_ptr(), from);
                let side = side.as_ref()?;
                (!side.data.is_null()).then(|| {
                    (
                        to,
                        std::slice::from_raw_parts(side.data, side.size).to_vec(),
                    )
                })
            }
        })
        .collect()
}

/// Copies the side data entries of the kinds `wanted` from one array to
/// another, replacing any of the same kind there.
///
/// # Safety
///
/// `from` holds `count` valid entries (or is null), and `to` and
/// `to_count` are an array that `av_packet_side_data_new` may grow.
unsafe fn copy_side_data(
    from: *const ffi::AVPacketSideData,
    count: i32,
    to: &mut *mut ffi::AVPacketSideData,
    to_count: &mut i32,
    wanted: impl Fn(ffi::AVPacketSideDataType) -> bool,
) -> Result<()> {
    if from.is_null() || count <= 0 {
        return Ok(());
    }
    // SAFETY: as the caller promises.
    unsafe {
        for entry in std::slice::from_raw_parts(from, count as usize) {
            if !wanted(entry.type_) || entry.data.is_null() {
                continue;
            }
            let copy = ffi::av_packet_side_data_new(to, to_count, entry.type_, entry.size, 0);
            if copy.is_null() {
                bail!("could not keep the picture’s metadata");
            }
            std::ptr::copy_nonoverlapping(entry.data, (*copy).data, entry.size);
        }
    }
    Ok(())
}

/// Whether a stream tag is one of the statistics Matroska muxers write
/// ("BPS", "NUMBER_OF_BYTES-eng", "_STATISTICS_TAGS"): true of the stream
/// they were measured on, and of no other.
pub(crate) fn is_statistic(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    key == "BPS"
        || key.starts_with("BPS-")
        || key.starts_with("NUMBER_OF_")
        || key.starts_with("_STATISTICS_")
}

/// Writes every packet the encoder has ready. Its packets count time in
/// `from` (the encoder was given the stream's time base); the output
/// stream counts in `to`.
fn drain(
    encoder: &mut ff::encoder::video::Encoder,
    target: &mut ff::format::context::Output,
    index: usize,
    from: ff::Rational,
    to: ff::Rational,
) -> Result<()> {
    let mut packet = ff::Packet::empty();
    loop {
        match encoder.receive_packet(&mut packet) {
            Ok(()) => {}
            Err(ff::Error::Eof) => return Ok(()),
            Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => return Ok(()),
            Err(e) => return Err(e).context("could not encode a frame"),
        }
        packet.rescale_ts(from, to);
        packet.set_position(-1);
        packet.set_stream(index);
        packet
            .write_interleaved(target)
            .context("could not write a packet")?;
    }
}

/// Turns decoded frames into the frames the encoder is given.
struct Picture {
    recipe: Recipe,
    /// The time given to the last frame, which the next must come after.
    last_pts: Option<i64>,
    frames: u64,
}

impl Picture {
    /// `frame` at the recipe's size and pixel format, with its time, its
    /// colours and its HDR metadata, and nothing of how it was coded.
    fn prepare(
        &mut self,
        scaler: &mut Scaler,
        frame: &ff::frame::Video,
    ) -> Result<ff::frame::Video> {
        let mut out = ff::frame::Video::empty();
        out.set_format(self.recipe.encoder.pixel());
        out.set_width(self.recipe.width);
        out.set_height(self.recipe.height);
        // Said before resizing, so the picture is resized and nothing
        // else: no conversion between colour spaces or ranges.
        out.set_color_space(frame.color_space());
        out.set_color_range(frame.color_range());
        out.set_color_primaries(frame.color_primaries());
        out.set_color_transfer_characteristic(frame.color_transfer_characteristic());
        // SAFETY: both frames are valid; `out` has no buffers yet and the
        // scaler allocates them. Properties are copied, not shared.
        unsafe {
            (*out.as_mut_ptr()).chroma_location = (*frame.as_ptr()).chroma_location;
            if ffi::sws_scale_frame(scaler.0, out.as_mut_ptr(), frame.as_ptr()) < 0 {
                bail!("could not resize a frame");
            }
            if ffi::av_frame_copy_props(out.as_mut_ptr(), frame.as_ptr()) < 0 {
                bail!("could not keep a frame’s properties");
            }
            // Which frames are key frames is the encoder's to decide.
            let raw = &mut *out.as_mut_ptr();
            raw.pict_type = ffi::AVPictureType::NONE;
            raw.flags &= !ffi::AV_FRAME_FLAG_KEY;
        }
        // Encoders want times that only go forwards.
        let pts = match (frame.timestamp(), self.last_pts) {
            (Some(pts), Some(last)) => pts.max(last + 1),
            (Some(pts), None) => pts,
            (None, Some(last)) => last + 1,
            (None, None) => 0,
        };
        self.last_pts = Some(pts);
        self.frames += 1;
        out.set_pts(Some(pts));
        Ok(out)
    }
}

/// libswscale, set to resize with Lanczos on every core. It works out the
/// conversion from each pair of frames it is handed.
struct Scaler(*mut ffi::SwsContext);

impl Scaler {
    fn new() -> Result<Scaler> {
        // SAFETY: a fresh context, ours until dropped.
        unsafe {
            let context = ffi::sws_alloc_context();
            if context.is_null() {
                bail!("could not set up resizing");
            }
            (*context).flags = ffi::SwsFlags::LANCZOS.0 as _;
            // Zero asks for one thread per core.
            (*context).threads = 0;
            Ok(Scaler(context))
        }
    }
}

impl Drop for Scaler {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` and freed once, here.
        unsafe { ffi::sws_free_context(&mut self.0) };
    }
}

/// Seconds the new file's length may differ from the original's.
const LENGTH_SLACK: f64 = 1.;

/// Seconds before the end from which the new file is decoded, to see
/// that it was written to the end.
const TAIL: f64 = 3.;

/// Checks that the file at `output` can stand in for the one `original`
/// describes: it opens, runs as long, has every stream, its video and
/// the audio tracks that were shrunk are the codecs asked for, and its
/// last seconds decode. Run before an original
/// is replaced.
pub fn verify(original: &MediaInfo, output: &Path, recipe: &Recipe) -> Result<()> {
    let new = probe::probe(output).context("the new file can’t be read")?;
    if (new.duration - original.duration).abs() > LENGTH_SLACK {
        bail!(
            "the new file runs {} and the original {}",
            crate::format::duration(new.duration),
            crate::format::duration(original.duration)
        );
    }
    if new.streams.len() != original.streams.len() {
        bail!(
            "the new file has {} of the original’s {}",
            crate::format::count(new.streams.len(), "stream"),
            original.streams.len()
        );
    }
    for (was, is) in original.streams.iter().zip(&new.streams) {
        let same = if was.index == recipe.stream {
            is.kind == StreamKind::Video && is.codec == recipe.encoder.codec()
        } else if let Some(to) = audio::target(was, recipe.audio) {
            is.kind == StreamKind::Audio
                && is.codec == audio::CODEC
                && is.channels == Some(to.channels)
        } else {
            is.kind == was.kind && is.codec == was.codec
        };
        if !same {
            bail!("stream {} is not what it should be", was.index + 1);
        }
    }
    decodes_to_the_end(output, recipe.stream, new.duration)
}

/// Decodes a frame from the last seconds of the video at `stream`.
fn decodes_to_the_end(path: &Path, stream: usize, duration: f64) -> Result<()> {
    let mut input = ff::format::input(path).context("the new file can’t be read")?;
    let video = input.stream(stream).context("the new video is missing")?;
    let mut decoder = ff::codec::context::Context::from_parameters(video.parameters())?
        .decoder()
        .video()?;
    // SAFETY: reading a plain field of the open format context.
    let start = probe::seconds(unsafe { (*input.as_ptr()).start_time });
    let at = ((start + duration - TAIL).max(0.) * f64::from(ffi::AV_TIME_BASE)) as i64;
    input
        .seek(at, ..=at)
        .context("the new file can’t be searched")?;
    let mut frame = ff::frame::Video::empty();
    for item in input.packets() {
        let (from, packet) = item.context("the end of the new file can’t be read")?;
        if from.index() != stream || decoder.send_packet(&packet).is_err() {
            continue;
        }
        if decoder.receive_frame(&mut frame).is_ok() {
            return Ok(());
        }
    }
    decoder.send_eof().ok();
    if decoder.receive_frame(&mut frame).is_ok() {
        return Ok(());
    }
    bail!("the end of the new video doesn’t play")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_tags_are_told_from_the_rest() {
        for key in [
            "BPS",
            "BPS-eng",
            "NUMBER_OF_FRAMES",
            "number_of_bytes-eng",
            "_STATISTICS_WRITING_APP",
        ] {
            assert!(is_statistic(key), "{key}");
        }
        for key in ["title", "language", "DURATION", "BPSX", "handler_name"] {
            assert!(!is_statistic(key), "{key}");
        }
    }

    #[test]
    fn key_frames_come_every_few_seconds_whatever_the_rate() {
        assert_eq!(key_frame_interval(Some(24000. / 1001.)), 120);
        assert_eq!(key_frame_interval(Some(60.)), 300);
        // A video that gives no rate, or a nonsense one, is taken as 24.
        assert_eq!(key_frame_interval(None), 120);
        assert_eq!(key_frame_interval(Some(0.)), 120);
        assert_eq!(key_frame_interval(Some(f64::NAN)), 120);
    }

    #[test]
    fn each_encoder_names_what_it_writes() {
        assert_eq!(Encoder::Fast.codec(), "hevc");
        assert_eq!(Encoder::Smallest.codec(), "av1");
        assert_eq!(Encoder::default(), Encoder::Fast);
        assert_eq!(Quality::default(), Quality::Balanced);
    }
}
