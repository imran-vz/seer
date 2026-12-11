//! Reads container and stream information with libavformat. No decoding:
//! a Dolby Vision stream's first packets are looked through for its
//! metadata, and that is all that is read beyond the headers.

use anyhow::{Context, Result};
use ff::ffi;
use ff::format::stream::Disposition;
use ff::media::Type;
use ffmpeg_the_third as ff;
use serde::{Deserialize, Serialize};
use std::ffi::CStr;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
    Attachment,
    Data,
}

impl From<Type> for StreamKind {
    fn from(medium: Type) -> StreamKind {
        match medium {
            Type::Video => StreamKind::Video,
            Type::Audio => StreamKind::Audio,
            Type::Subtitle => StreamKind::Subtitle,
            Type::Attachment => StreamKind::Attachment,
            _ => StreamKind::Data,
        }
    }
}

impl StreamKind {
    pub fn label(self) -> &'static str {
        match self {
            StreamKind::Video => "Video",
            StreamKind::Audio => "Audio",
            StreamKind::Subtitle => "Subtitle",
            StreamKind::Attachment => "Attachment",
            StreamKind::Data => "Data",
        }
    }
}

/// A video stream's Dolby Vision: its configuration record, and whether
/// the stream really carries the metadata (the RPU) the record promises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DolbyVision {
    /// 5, 7, 8, 10…
    pub profile: u8,
    pub level: u8,
    /// What the picture underneath is without the metadata: 0 none (its
    /// colours are wrong without it), 1 HDR10, 2 SDR, 4 HLG, 6 HDR10 as
    /// on a UHD Blu-ray.
    pub compatibility: u8,
    /// A second layer of picture (profile 7's), which only Dolby Vision
    /// players use.
    pub enhancement: bool,
    /// Whether the stream's first frames carry the metadata. Some files
    /// keep the record after the metadata itself was lost.
    pub metadata: bool,
}

impl DolbyVision {
    /// Whether the picture stands on its own without the metadata.
    pub fn compatible(&self) -> bool {
        self.compatibility != 0
    }

    /// What the picture underneath is: "HDR10", "SDR", "HLG". `None` when
    /// it isn't one of those.
    pub fn base(&self) -> Option<&'static str> {
        match self.compatibility {
            1 | 6 => Some("HDR10"),
            2 => Some("SDR"),
            4 => Some("HLG"),
            _ => None,
        }
    }

    /// Why a file with it isn't re-encoded, as a re-encode's error says
    /// it; `None` when it can be. Seer doesn't re-encode Dolby
    /// Vision, since the new file would lose the metadata. A record whose
    /// metadata is already gone loses nothing, unless the picture needs it
    /// (profile 5).
    pub fn refusal(&self) -> Option<&'static str> {
        match (self.metadata, self.compatible()) {
            (true, _) => Some("Seer doesn’t re-encode Dolby Vision: the new file would lose it"),
            (false, false) => Some("its picture needs Dolby Vision metadata the file has lost"),
            (false, true) => None,
        }
    }

    /// How it is known: "8.1", "7", "5". Profiles that come in flavours
    /// say which picture is underneath.
    pub fn name(&self) -> String {
        match self.profile {
            8..=10 => format!("{}.{}", self.profile, self.compatibility),
            profile => profile.to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamFlags {
    pub default: bool,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub visual_impaired: bool,
    pub commentary: bool,
    pub original: bool,
    pub dub: bool,
    /// Cover art stored as a video stream.
    pub attached_picture: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stream {
    pub index: usize,
    pub kind: StreamKind,
    /// Short codec name, e.g. "hevc".
    pub codec: String,
    pub codec_description: Option<String>,
    pub profile: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub flags: StreamFlags,
    /// Bits per second as declared by the container, when it declares one.
    pub bit_rate: Option<u64>,
    pub duration: Option<f64>,
    pub tags: Vec<(String, String)>,

    // Video
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub pixel_format: Option<String>,
    pub bit_depth: Option<u32>,
    pub color_space: Option<String>,
    pub color_transfer: Option<String>,
    pub color_primaries: Option<String>,
    /// What the stream says of Dolby Vision, when it says it is.
    #[serde(default)]
    pub dolby_vision: Option<DolbyVision>,

    // Audio
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub channel_layout: Option<String>,
}

impl Stream {
    /// A stream that says nothing about itself beyond its codec.
    pub fn new(index: usize, kind: StreamKind, codec: impl Into<String>) -> Stream {
        Stream {
            index,
            kind,
            codec: codec.into(),
            codec_description: None,
            profile: None,
            language: None,
            title: None,
            flags: StreamFlags::default(),
            bit_rate: None,
            duration: None,
            tags: Vec::new(),
            width: None,
            height: None,
            frame_rate: None,
            pixel_format: None,
            bit_depth: None,
            color_space: None,
            color_transfer: None,
            color_primaries: None,
            dolby_vision: None,
            sample_rate: None,
            channels: None,
            channel_layout: None,
        }
    }

    /// "HDR10", "HLG" or "Dolby Vision"-style label from the transfer curve.
    pub fn dynamic_range(&self) -> Option<&'static str> {
        match self.color_transfer.as_deref()? {
            "smpte2084" => Some("HDR"),
            "arib-std-b67" => Some("HLG"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chapter {
    pub start: f64,
    pub end: f64,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaInfo {
    /// Short demuxer name, e.g. "matroska,webm".
    pub container: String,
    pub container_description: String,
    /// Seconds. Zero when the container does not know.
    pub duration: f64,
    /// Overall bits per second. Zero when unknown.
    pub bit_rate: u64,
    pub tags: Vec<(String, String)>,
    pub streams: Vec<Stream>,
    pub chapters: Vec<Chapter>,
}

impl MediaInfo {
    pub fn streams_of(&self, kind: StreamKind) -> impl Iterator<Item = &Stream> {
        self.streams.iter().filter(move |s| s.kind == kind)
    }

    /// The main picture stream, ignoring cover art.
    pub fn primary_video(&self) -> Option<&Stream> {
        self.streams_of(StreamKind::Video)
            .find(|s| !s.flags.attached_picture)
    }

    pub fn primary_audio(&self) -> Option<&Stream> {
        let mut audio = self.streams_of(StreamKind::Audio);
        let first = audio.next()?;
        Some(
            self.streams_of(StreamKind::Audio)
                .find(|s| s.flags.default)
                .unwrap_or(first),
        )
    }
}

pub fn probe(path: &Path) -> Result<MediaInfo> {
    let mut input =
        ff::format::input(path).with_context(|| format!("could not read {}", path.display()))?;

    let duration = seconds(input.duration());

    let mut streams: Vec<Stream> = input.streams().map(|s| read_stream(&s)).collect();
    // Whether a Dolby Vision stream has its metadata is in its packets.
    for stream in &mut streams {
        if let Some(dv) = &mut stream.dolby_vision {
            dv.metadata = carries_metadata(&mut input, stream.index);
        }
    }
    let chapters = input
        .chapters()
        .map(|c| {
            let tb = f64::from(c.time_base());
            Chapter {
                start: c.start() as f64 * tb,
                end: c.end() as f64 * tb,
                title: c.metadata().get("title").map(str::to_owned),
            }
        })
        .collect();

    Ok(MediaInfo {
        container: input.format().name().to_owned(),
        container_description: input.format().description().to_owned(),
        duration,
        bit_rate: input.bit_rate().max(0) as u64,
        tags: tags(input.metadata().iter()),
        streams,
        chapters,
    })
}

/// Seconds from a timestamp in FFmpeg's own time base, as the container's
/// duration and start are given. Zero when it is unset or negative.
pub(crate) fn seconds(timestamp: i64) -> f64 {
    match timestamp {
        t if t > 0 => t as f64 / f64::from(ffi::AV_TIME_BASE),
        _ => 0.,
    }
}

/// A stream's language tag, unless it is FFmpeg's "und" for undetermined.
pub(crate) fn language(meta: &ff::DictionaryRef) -> Option<String> {
    meta.get("language")
        .filter(|l| *l != "und")
        .map(str::to_owned)
}

fn read_stream(stream: &ff::Stream) -> Stream {
    let params = stream.parameters();
    let disposition = stream.disposition();
    let meta = stream.metadata();
    let id = params.id();
    // SAFETY: the parameters pointer is valid for the life of `stream`.
    let raw = unsafe { &*params.as_ptr() };

    let kind = StreamKind::from(params.medium());

    let descriptor = unsafe { ffi::avcodec_descriptor_get(raw.codec_id).as_ref() };
    let codec_description = descriptor.and_then(|d| c_string(d.long_name));
    let profile = c_string(unsafe { ffi::avcodec_profile_name(raw.codec_id, raw.profile) });

    let tb = f64::from(stream.time_base());
    let duration = (stream.duration() > 0).then(|| stream.duration() as f64 * tb);
    let bit_rate = match params.bit_rate() {
        b if b > 0 => Some(b as u64),
        // Matroska keeps per-stream statistics in tags.
        _ => meta.get("BPS").and_then(|v| v.parse().ok()),
    };

    let mut out = Stream {
        codec_description,
        profile,
        language: language(&meta),
        title: meta.get("title").map(str::to_owned),
        flags: StreamFlags {
            default: disposition.contains(Disposition::DEFAULT),
            forced: disposition.contains(Disposition::FORCED),
            hearing_impaired: disposition.contains(Disposition::HEARING_IMPAIRED),
            visual_impaired: disposition.contains(Disposition::VISUAL_IMPAIRED),
            commentary: disposition.contains(Disposition::COMMENT),
            original: disposition.contains(Disposition::ORIGINAL),
            dub: disposition.contains(Disposition::DUB),
            attached_picture: disposition.contains(Disposition::ATTACHED_PIC),
        },
        bit_rate,
        duration,
        tags: tags(meta.iter()),
        ..Stream::new(stream.index(), kind, id.name())
    };

    match kind {
        StreamKind::Video => {
            out.width = Some(params.width()).filter(|w| *w > 0);
            out.height = Some(params.height()).filter(|h| *h > 0);
            let rate = stream.avg_frame_rate();
            if rate.numerator() > 0 && rate.denominator() > 0 && !out.flags.attached_picture {
                out.frame_rate = Some(f64::from(rate));
            }
            // SAFETY: for video streams `format` is an AVPixelFormat value;
            // libav returns null for unknown values.
            unsafe {
                let format: ffi::AVPixelFormat = std::mem::transmute(raw.format);
                out.pixel_format = c_string(ffi::av_get_pix_fmt_name(format));
                if let Some(desc) = ffi::av_pix_fmt_desc_get(format).as_ref() {
                    out.bit_depth = Some(desc.comp[0].depth as u32).filter(|d| *d > 0);
                }
            }
            out.dolby_vision = dolby_vision_record(stream);
            out.color_space = params.color_space().name().map(str::to_owned);
            out.color_transfer = params
                .color_transfer_characteristic()
                .name()
                .map(str::to_owned);
            out.color_primaries = params.color_primaries().name().map(str::to_owned);
            for unknown in [
                &mut out.color_space,
                &mut out.color_transfer,
                &mut out.color_primaries,
            ] {
                if unknown.as_deref() == Some("unknown") {
                    *unknown = None;
                }
            }
        }
        StreamKind::Audio => {
            out.sample_rate = Some(params.sample_rate()).filter(|r| *r > 0);
            let layout = params.ch_layout();
            out.channels = Some(layout.channels()).filter(|c| *c > 0);
            out.channel_layout = Some(layout.description()).filter(|d| !d.is_empty());
            out.bit_depth = Some(params.bits_per_raw_sample()).filter(|d| *d > 0);
        }
        _ => {}
    }
    out
}

/// A stream's Dolby Vision configuration record, when it has one. Whether
/// the metadata is there is left for [`carries_metadata`] to say; until
/// then it is taken to be.
pub(crate) fn dolby_vision_record(stream: &ff::Stream) -> Option<DolbyVision> {
    // SAFETY: the parameters are valid for the life of `stream`, the side
    // data array is as long as its count says, and each entry's data is
    // as long as its size says.
    let bytes = unsafe {
        let params = &*stream.parameters().as_ptr();
        if params.coded_side_data.is_null() || params.nb_coded_side_data <= 0 {
            return None;
        }
        let entry =
            std::slice::from_raw_parts(params.coded_side_data, params.nb_coded_side_data as usize)
                .iter()
                .find(|entry| entry.type_ == ffi::AVPacketSideDataType::DOVI_CONF)?;
        if entry.data.is_null() {
            return None;
        }
        std::slice::from_raw_parts(entry.data, entry.size)
    };
    record_from(bytes)
}

/// An `AVDOVIDecoderConfigurationRecord`, which is all single bytes:
/// version major and minor, profile, level, then the RPU, EL and BL
/// flags and the compatibility id.
fn record_from(bytes: &[u8]) -> Option<DolbyVision> {
    if bytes.len() < 8 {
        return None;
    }
    Some(DolbyVision {
        profile: bytes[2],
        level: bytes[3],
        compatibility: bytes[7],
        enhancement: bytes[5] != 0,
        metadata: true,
    })
}

/// Packets looked at, of every stream, before a Dolby Vision stream is
/// said to have no metadata. Every frame carries it, so the first few say.
const METADATA_PACKETS: usize = 64;

/// Whether the HEVC stream `index` of `input` carries Dolby Vision
/// metadata (an RPU) in its first packets. Other codecs carry it in ways
/// not looked for here, and are taken to. Reads from the start, and leaves
/// `input` wherever the look ended.
pub(crate) fn carries_metadata(input: &mut ff::format::context::Input, index: usize) -> bool {
    let Some(stream) = input.stream(index) else {
        return false;
    };
    let params = stream.parameters();
    if params.id() != ff::codec::Id::HEVC {
        return true;
    }
    // SAFETY: the extradata is as long as its size says.
    let length_size = unsafe {
        let raw = &*params.as_ptr();
        match raw.extradata.is_null() {
            true => None,
            false => hevc_length_size(std::slice::from_raw_parts(
                raw.extradata,
                raw.extradata_size.max(0) as usize,
            )),
        }
    };
    let mut looked = 0;
    for (stream, packet) in input.packets().take(METADATA_PACKETS).flatten() {
        if stream.index() != index {
            continue;
        }
        let found = packet.data().is_some_and(|data| has_rpu(data, length_size));
        if found {
            return true;
        }
        looked += 1;
        if looked >= 8 {
            break;
        }
    }
    false
}

/// How many bytes give each NAL unit's length in an HEVC stream whose
/// extradata is `extradata`: from its `hvcC` record. `None` when the
/// stream is in start codes (Annex B) instead.
fn hevc_length_size(extradata: &[u8]) -> Option<usize> {
    match extradata {
        [1, ..] if extradata.len() >= 23 => Some(usize::from(extradata[21] & 3) + 1),
        _ => None,
    }
}

/// Whether an HEVC packet holds a Dolby Vision RPU: a NAL unit of type 62.
/// Units are length-prefixed with `length_size` bytes, or else found by
/// their start codes.
fn has_rpu(data: &[u8], length_size: Option<usize>) -> bool {
    let rpu = |header: u8| (header >> 1) & 0x3f == 62;
    match length_size {
        Some(size) => {
            let mut at = 0;
            while at + size < data.len() {
                let length = data[at..at + size]
                    .iter()
                    .fold(0usize, |length, byte| (length << 8) | usize::from(*byte));
                if rpu(data[at + size]) {
                    return true;
                }
                at += size + length;
            }
            false
        }
        None => data
            .windows(4)
            .any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && rpu(w[3])),
    }
}

fn tags<'a>(iter: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<(String, String)> {
    iter.map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
}

fn c_string(ptr: *const std::ffi::c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: libav returns static, NUL-terminated strings here.
    Some(
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(test)]
mod dolby_vision_tests {
    use super::*;

    #[test]
    fn the_record_says_the_profile_and_the_picture_underneath() {
        let record = [1, 0, 8, 6, 1, 0, 1, 1, 0];
        let dv = record_from(&record).unwrap();
        assert_eq!((dv.profile, dv.level, dv.compatibility), (8, 6, 1));
        assert_eq!(dv.name(), "8.1");
        assert_eq!(dv.base(), Some("HDR10"));
        assert!(dv.compatible() && !dv.enhancement);
        let seven = record_from(&[1, 0, 7, 6, 1, 1, 1, 6]).unwrap();
        assert_eq!(seven.name(), "7");
        assert!(seven.enhancement && seven.compatible());
        let five = record_from(&[1, 0, 5, 6, 1, 0, 1, 0]).unwrap();
        assert!(!five.compatible());
        assert_eq!(five.base(), None);
        assert_eq!(record_from(&[1, 0, 8]), None);
    }

    #[test]
    fn an_rpu_is_found_among_a_packets_units() {
        // Two length-prefixed units: a slice (type 1), then an RPU (62).
        let slice = [0, 0, 0, 3, 0x02, 0x01, 0xaa];
        let rpu = [0, 0, 0, 2, 0x7c, 0x01];
        assert!(!has_rpu(&slice, Some(4)));
        assert!(has_rpu(&[&slice[..], &rpu[..]].concat(), Some(4)));
        // In start codes.
        assert!(has_rpu(
            &[0, 0, 0, 1, 0x02, 0x01, 0, 0, 1, 0x7c, 0x01],
            None
        ));
        assert!(!has_rpu(&[0, 0, 0, 1, 0x02, 0x01], None));
        // A length past the end stops the look.
        assert!(!has_rpu(&[0, 0, 0xff, 0xff, 0x02], Some(4)));
        assert_eq!(hevc_length_size(&[1; 23]), Some(2));
        assert_eq!(hevc_length_size(&[0, 0, 0, 1]), None);
    }
}
