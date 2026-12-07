//! Shrinks a lossless audio track while a file is re-encoded: TrueHD,
//! DTS-HD Master Audio, FLAC and PCM become E-AC-3 (Dolby Digital Plus),
//! which every player and receiver that plays the original also plays.
//!
//! [`target`] decides, from what a probe found, whether a track is
//! converted and to what; planning, encoding and the check before a swap
//! all ask it, so they agree. A lossy track is never encoded again, and a
//! track that carries Dolby Atmos or DTS:X is only ever copied, since its
//! objects would be lost. 7.1 becomes 5.1 only when the rule asks for it;
//! otherwise a 7.1 track is left as it is, E-AC-3 here reaching no further
//! than 5.1.
//!
//! [`Track`] does the work for one track: decode, mix and resample to
//! what the encoder takes, cut into the encoder's frames, encode, write.
//! The sound keeps its place in time: it starts where the original
//! started, and a gap in the original is filled with silence.

use crate::probe::{Stream, StreamKind};
use crate::recommend;
use anyhow::{Context, Result, bail};
use ff::ffi;
use ffmpeg_the_third as ff;
use serde::{Deserialize, Serialize};

/// What Re-encode does with a file's audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Rule {
    /// Every track is copied as it is.
    #[default]
    Keep,
    /// Lossless tracks of up to 5.1 become E-AC-3.
    ShrinkLossless,
    /// As [`Rule::ShrinkLossless`], and lossless 7.1 is mixed down to 5.1.
    FoldSurround,
}

/// The codec a converted track is written in, as FFmpeg names it.
pub const CODEC: &str = "eac3";

/// What a track is converted to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub channels: u32,
    /// Bits a second.
    pub bit_rate: u64,
}

/// Bits a second E-AC-3 is given for a number of channels: enough that it
/// is not told from the original on a home system.
fn bit_rate(channels: u32) -> u64 {
    match channels {
        1 => 128_000,
        2 => 224_000,
        _ => 640_000,
    }
}

/// A track must be at least this many times the size it would come to
/// for converting it to be worth the loss, when its size is known.
const WORTH_SHRINKING: f64 = 1.5;

/// Whether a track carries sound objects on top of its channels (Dolby
/// Atmos, DTS:X), which only a copy keeps.
pub fn has_objects(stream: &Stream) -> bool {
    stream
        .profile
        .as_deref()
        .is_some_and(|profile| profile.contains("Atmos") || profile.contains("DTS:X"))
}

/// What `rule` converts `stream` to. `None` when the track is copied: it
/// is not audio, not lossless, carries objects, has a layout E-AC-3 does
/// not take as it is, or is small already.
pub fn target(stream: &Stream, rule: Rule) -> Option<Target> {
    if rule == Rule::Keep
        || stream.kind != StreamKind::Audio
        || !recommend::is_lossless(stream)
        || has_objects(stream)
    {
        return None;
    }
    let channels = match stream.channels? {
        count @ (1 | 2 | 6) => count,
        8 if rule == Rule::FoldSurround => 6,
        _ => return None,
    };
    let bit_rate = bit_rate(channels);
    if stream
        .bit_rate
        .is_some_and(|now| (now as f64) < bit_rate as f64 * WORTH_SHRINKING)
    {
        return None;
    }
    Some(Target { channels, bit_rate })
}

/// Whether a track's title names what the track no longer is ("TrueHD
/// 7.1", "DTS-HD MA"), so that it is dropped when the track is converted.
fn is_stale(title: &str, folded: bool) -> bool {
    let title = title.to_ascii_lowercase();
    [
        "truehd",
        "true-hd",
        "dts",
        "flac",
        "pcm",
        "alac",
        "lossless",
        "master audio",
    ]
    .iter()
    .any(|name| title.contains(name))
        || (folded && title.contains("7.1"))
}

/// Sample rates E-AC-3 is written at.
const RATES: [i32; 3] = [48_000, 44_100, 32_000];

/// The sample format the encoder takes.
const FORMAT: ffi::AVSampleFormat = ffi::AVSampleFormat::FLTP;

/// A gap in the original longer than this many samples is filled with
/// silence; anything shorter is a rounding of its timestamps.
const GAP: i64 = 2_400;

/// The longest silence put in for one gap, in seconds. A larger jump is
/// a broken timestamp, not a pause.
const LONGEST_GAP: i64 = 600;

/// How a decoded frame is laid out, which the resampler is set up for.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Shape {
    format: i32,
    rate: i32,
    channels: i32,
}

/// One track being converted.
pub(crate) struct Track {
    decoder: ff::decoder::Audio,
    encoder: ff::encoder::audio::Encoder,
    resampler: *mut ffi::SwrContext,
    /// What the resampler was set up to take.
    shape: Option<Shape>,
    /// Converted samples waiting to fill a frame.
    waiting: *mut ffi::AVAudioFifo,
    /// The stream's index in the output.
    index: usize,
    /// What the original's timestamps count in, and the output's.
    from: ff::Rational,
    to: ff::Rational,
    rate: i32,
    channels: i32,
    /// The time, in samples, of the next sample handed to the encoder.
    next: Option<i64>,
}

impl Track {
    /// A decoder for `stream` and an encoder for `target`.
    pub(crate) fn open(stream: &ff::Stream, target: Target, global_header: bool) -> Result<Track> {
        let decoder = ff::codec::context::Context::from_parameters(stream.parameters())?
            .decoder()
            .audio()
            .context("could not start decoding an audio track")?;
        let codec = ff::encoder::find_by_name(CODEC)
            .with_context(|| format!("this FFmpeg has no {CODEC} encoder"))?;
        let mut encoder = ff::codec::context::Context::new_with_codec(codec)
            .encoder()
            .audio()?;
        let source = decoder.rate() as i32;
        let rate = match RATES.contains(&source) {
            true => source,
            false => RATES[0],
        };
        let channels = target.channels as i32;
        // SAFETY: the encoder context is ours and not yet open.
        unsafe {
            let to = &mut *encoder.as_mut_ptr();
            to.sample_fmt = FORMAT;
            to.sample_rate = rate;
            to.bit_rate = target.bit_rate as i64;
            to.time_base = ffi::AVRational { num: 1, den: rate };
            ffi::av_channel_layout_default(&mut to.ch_layout, channels);
            if global_header {
                to.flags |= ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            }
        }
        let encoder = encoder
            .open()
            .with_context(|| format!("could not start the {CODEC} encoder"))?;
        // SAFETY: a fresh queue, ours until dropped.
        let waiting =
            unsafe { ffi::av_audio_fifo_alloc(FORMAT, channels, encoder.frame_size() as i32 * 2) };
        if waiting.is_null() {
            bail!("could not set up an audio track");
        }
        Ok(Track {
            decoder,
            encoder,
            resampler: std::ptr::null_mut(),
            shape: None,
            waiting,
            index: 0,
            from: stream.time_base(),
            to: ff::Rational::new(1, rate),
            rate,
            channels,
            next: None,
        })
    }

    /// Adds to `target` the stream this track writes, in place of
    /// `stream`: the encoder's parameters, `stream`'s language, tags and
    /// dispositions, without what was true only of the original.
    pub(crate) fn add_stream(
        &mut self,
        target: &mut ff::format::context::Output,
        stream: &ff::Stream,
    ) -> Result<()> {
        let folded = stream.parameters().ch_layout().channels() as i32 != self.channels;
        let stale: Vec<std::ffi::CString> = stream
            .metadata()
            .iter()
            .filter(|(key, value)| {
                crate::transcode::is_statistic(key)
                    || (key.eq_ignore_ascii_case("title") && is_stale(value, folded))
            })
            .filter_map(|(key, _)| std::ffi::CString::new(key).ok())
            .collect();
        // SAFETY: both contexts are open and outlive these pointers; the
        // new stream is owned by `target`.
        unsafe {
            let from = stream.as_ptr();
            let to = ffi::avformat_new_stream(target.as_mut_ptr(), std::ptr::null());
            if to.is_null() {
                bail!("could not add a stream to the output");
            }
            if ffi::avcodec_parameters_from_context((*to).codecpar, self.encoder.as_ptr()) < 0 {
                bail!("could not describe the encoded audio");
            }
            (*(*to).codecpar).codec_tag = 0;
            (*to).time_base = ffi::AVRational {
                num: 1,
                den: self.rate,
            };
            (*to).disposition = (*from).disposition;
            ffi::av_dict_copy(&mut (*to).metadata, (*from).metadata, 0);
            for key in &stale {
                ffi::av_dict_set(&mut (*to).metadata, key.as_ptr(), std::ptr::null(), 0);
            }
            self.index = (*to).index as usize;
        }
        Ok(())
    }

    /// Says what the output counts this stream's time in, once its header
    /// is written.
    pub(crate) fn set_time_base(&mut self, to: ff::Rational) {
        self.to = to;
    }

    /// Takes one packet of the original and writes what comes of it.
    pub(crate) fn take(
        &mut self,
        packet: &ff::Packet,
        target: &mut ff::format::context::Output,
    ) -> Result<()> {
        // A damaged packet is skipped; the next one may be fine.
        if self.decoder.send_packet(packet).is_err() {
            return Ok(());
        }
        self.receive(target)
    }

    /// Writes what the decoder, the resampler and the encoder still hold.
    pub(crate) fn finish(&mut self, target: &mut ff::format::context::Output) -> Result<()> {
        self.decoder.send_eof().ok();
        self.receive(target)?;
        if !self.resampler.is_null() {
            // SAFETY: the resampler is set up; no input drains it.
            let held = unsafe { ffi::swr_get_out_samples(self.resampler, 0) };
            self.convert(std::ptr::null(), 0, held.max(0))?;
        }
        self.encode(true, target)?;
        self.encoder
            .send_eof()
            .context("could not finish an audio track")?;
        self.drain(target)
    }

    fn receive(&mut self, target: &mut ff::format::context::Output) -> Result<()> {
        let mut frame = ff::frame::Audio::empty();
        while self.decoder.receive_frame(&mut frame).is_ok() {
            self.resample(&frame)?;
            self.encode(false, target)?;
        }
        Ok(())
    }

    /// Puts one decoded frame, in the encoder's layout, rate and format,
    /// among the samples waiting.
    fn resample(&mut self, frame: &ff::frame::Audio) -> Result<()> {
        // SAFETY: `frame` is a decoded frame, valid for this call.
        let raw = unsafe { &*frame.as_ptr() };
        let shape = Shape {
            format: raw.format,
            rate: raw.sample_rate,
            channels: raw.ch_layout.nb_channels,
        };
        if shape.rate <= 0 || shape.channels <= 0 || raw.nb_samples <= 0 {
            return Ok(());
        }
        if self.shape != Some(shape) {
            self.set_up(raw, shape)?;
        }
        // SAFETY: the resampler is set up.
        let delayed = unsafe { ffi::swr_get_delay(self.resampler, i64::from(self.rate)) };
        // SAFETY: the queue is ours.
        let waiting = i64::from(unsafe { ffi::av_audio_fifo_size(self.waiting) });
        let at = frame.timestamp().map(|pts| {
            // SAFETY: plain arithmetic on two rationals.
            unsafe {
                ffi::av_rescale_q(
                    pts,
                    self.from.into(),
                    ffi::AVRational {
                        num: 1,
                        den: self.rate,
                    },
                )
            }
        });
        match (self.next, at) {
            // The sound starts where the original's did.
            (None, at) => self.next = Some(at.unwrap_or(0)),
            (Some(next), Some(at)) => {
                let gap = at - (next + waiting + delayed);
                if gap > GAP && gap < LONGEST_GAP * i64::from(self.rate) {
                    self.silence(gap as i32)?;
                }
            }
            (Some(_), None) => {}
        }
        // SAFETY: as above.
        let room = unsafe { ffi::swr_get_out_samples(self.resampler, raw.nb_samples) };
        self.convert(raw.extended_data as *const *const u8, raw.nb_samples, room)
    }

    /// Sets the resampler up for frames laid out as `raw` is.
    fn set_up(&mut self, raw: &ffi::AVFrame, shape: Shape) -> Result<()> {
        // SAFETY: the layouts are valid for the calls that read them and
        // freed after; the resampler is ours.
        unsafe {
            ffi::swr_free(&mut self.resampler);
            let mut input: ffi::AVChannelLayout = std::mem::zeroed();
            // A track that gives only a count is taken to be laid out as
            // that count usually is.
            match raw.ch_layout.order == ffi::AVChannelOrder::UNSPEC {
                true => ffi::av_channel_layout_default(&mut input, shape.channels),
                false => {
                    ffi::av_channel_layout_copy(&mut input, &raw.ch_layout);
                }
            }
            let mut output: ffi::AVChannelLayout = std::mem::zeroed();
            ffi::av_channel_layout_default(&mut output, self.channels);
            let made = ffi::swr_alloc_set_opts2(
                &mut self.resampler,
                &output,
                FORMAT,
                self.rate,
                &input,
                ffi::AVSampleFormat(shape.format),
                shape.rate,
                0,
                std::ptr::null_mut(),
            );
            ffi::av_channel_layout_uninit(&mut input);
            ffi::av_channel_layout_uninit(&mut output);
            if made < 0 || ffi::swr_init(self.resampler) < 0 {
                ffi::swr_free(&mut self.resampler);
                bail!("could not convert an audio track’s channels");
            }
        }
        self.shape = Some(shape);
        Ok(())
    }

    /// A frame of the encoder's kind with room for `samples`.
    fn buffer(&self, samples: i32) -> Result<ff::frame::Audio> {
        let mut frame = ff::frame::Audio::empty();
        // SAFETY: the frame is ours and has no buffers yet.
        unsafe {
            let raw = &mut *frame.as_mut_ptr();
            raw.format = FORMAT.0;
            raw.sample_rate = self.rate;
            raw.nb_samples = samples;
            ffi::av_channel_layout_default(&mut raw.ch_layout, self.channels);
            if ffi::av_frame_get_buffer(raw, 0) < 0 {
                bail!("out of memory for an audio track");
            }
        }
        Ok(frame)
    }

    /// Runs `count` samples at `input` through the resampler (none drains
    /// it) and queues what comes out, at most `room` samples.
    fn convert(&mut self, input: *const *const u8, count: i32, room: i32) -> Result<()> {
        if room <= 0 {
            return Ok(());
        }
        let mut out = self.buffer(room)?;
        // SAFETY: `out` has room for `room` samples in the resampler's
        // output layout; `input` holds `count` samples in its input
        // layout, or is null with a count of zero.
        unsafe {
            let raw = &mut *out.as_mut_ptr();
            let made = ffi::swr_convert(
                self.resampler,
                raw.extended_data as *const *mut u8,
                room,
                input,
                count,
            );
            if made < 0 {
                bail!("could not convert an audio track");
            }
            if made > 0
                && ffi::av_audio_fifo_write(
                    self.waiting,
                    raw.extended_data as *const *mut libc::c_void,
                    made,
                ) < made
            {
                bail!("out of memory for an audio track");
            }
        }
        Ok(())
    }

    /// Queues `samples` of silence.
    fn silence(&mut self, samples: i32) -> Result<()> {
        let mut quiet = self.buffer(samples)?;
        // SAFETY: `quiet` has room for `samples` in every channel.
        unsafe {
            let raw = &mut *quiet.as_mut_ptr();
            ffi::av_samples_set_silence(
                raw.extended_data as *const *mut u8,
                0,
                samples,
                self.channels,
                FORMAT,
            );
            if ffi::av_audio_fifo_write(
                self.waiting,
                raw.extended_data as *const *mut libc::c_void,
                samples,
            ) < samples
            {
                bail!("out of memory for an audio track");
            }
        }
        Ok(())
    }

    /// Hands the encoder every full frame waiting, and with `all` the
    /// short one left at the end, then writes what the encoder has ready.
    fn encode(&mut self, all: bool, target: &mut ff::format::context::Output) -> Result<()> {
        let size = self.encoder.frame_size() as i32;
        loop {
            // SAFETY: the queue is ours.
            let waiting = unsafe { ffi::av_audio_fifo_size(self.waiting) };
            if waiting < size && !(all && waiting > 0) {
                break;
            }
            let samples = waiting.min(size);
            let mut frame = self.buffer(samples)?;
            // SAFETY: `frame` has room for `samples` in every channel.
            unsafe {
                let raw = &mut *frame.as_mut_ptr();
                if ffi::av_audio_fifo_read(
                    self.waiting,
                    raw.extended_data as *const *mut libc::c_void,
                    samples,
                ) < samples
                {
                    bail!("could not read an audio track’s samples");
                }
            }
            let at = self.next.unwrap_or(0);
            frame.set_pts(Some(at));
            self.next = Some(at + i64::from(samples));
            self.encoder
                .send_frame(&frame)
                .context("could not encode an audio track")?;
            self.drain(target)?;
        }
        Ok(())
    }

    /// Writes every packet the encoder has ready.
    fn drain(&mut self, target: &mut ff::format::context::Output) -> Result<()> {
        let mut packet = ff::Packet::empty();
        loop {
            match self.encoder.receive_packet(&mut packet) {
                Ok(()) => {}
                Err(ff::Error::Eof) => return Ok(()),
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => return Ok(()),
                Err(e) => return Err(e).context("could not encode an audio track"),
            }
            packet.rescale_ts(ff::Rational::new(1, self.rate), self.to);
            packet.set_position(-1);
            packet.set_stream(self.index);
            packet
                .write_interleaved(target)
                .context("could not write a packet")?;
        }
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        // SAFETY: both were allocated by this track and are freed once.
        unsafe {
            ffi::swr_free(&mut self.resampler);
            ffi::av_audio_fifo_free(self.waiting);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(codec: &str, channels: u32, bit_rate: Option<u64>) -> Stream {
        Stream {
            channels: Some(channels),
            bit_rate,
            ..Stream::new(1, StreamKind::Audio, codec)
        }
    }

    #[test]
    fn only_lossless_tracks_are_converted() {
        let lossless = track("truehd", 6, Some(3_500_000));
        assert_eq!(target(&lossless, Rule::Keep), None);
        assert_eq!(
            target(&lossless, Rule::ShrinkLossless),
            Some(Target {
                channels: 6,
                bit_rate: 640_000
            })
        );
        for codec in ["eac3", "ac3", "aac", "opus", "dts"] {
            let lossy = track(codec, 6, Some(1_500_000));
            assert_eq!(target(&lossy, Rule::FoldSurround), None, "{codec}");
        }
        let master = Stream {
            profile: Some("DTS-HD MA".into()),
            ..track("dts", 6, Some(4_000_000))
        };
        assert!(target(&master, Rule::ShrinkLossless).is_some());
        let stereo = track("flac", 2, Some(900_000));
        assert_eq!(
            target(&stereo, Rule::ShrinkLossless).map(|to| to.bit_rate),
            Some(224_000)
        );
        // Not a video, whatever it is coded as.
        let picture = Stream::new(0, StreamKind::Video, "flac");
        assert_eq!(target(&picture, Rule::ShrinkLossless), None);
    }

    #[test]
    fn seven_point_one_is_folded_only_when_asked() {
        let wide = track("truehd", 8, Some(5_000_000));
        assert_eq!(target(&wide, Rule::ShrinkLossless), None);
        assert_eq!(
            target(&wide, Rule::FoldSurround),
            Some(Target {
                channels: 6,
                bit_rate: 640_000
            })
        );
        // A layout E-AC-3 is not given here is left alone.
        assert_eq!(target(&track("flac", 4, None), Rule::FoldSurround), None);
    }

    #[test]
    fn objects_and_small_tracks_are_copied() {
        let atmos = Stream {
            profile: Some("Dolby TrueHD + Dolby Atmos".into()),
            ..track("truehd", 8, Some(5_000_000))
        };
        assert!(has_objects(&atmos));
        assert_eq!(target(&atmos, Rule::FoldSurround), None);
        let dts_x = Stream {
            profile: Some("DTS-HD MA + DTS:X".into()),
            ..track("dts", 8, Some(5_000_000))
        };
        assert_eq!(target(&dts_x, Rule::FoldSurround), None);
        // A quiet 16-bit stereo track is barely larger than it would be.
        let small = track("flac", 2, Some(300_000));
        assert_eq!(target(&small, Rule::ShrinkLossless), None);
        // A size nobody declared does not stop it.
        assert!(target(&track("flac", 2, None), Rule::ShrinkLossless).is_some());
    }

    #[test]
    fn a_title_that_names_the_old_format_is_dropped() {
        for title in ["TrueHD 5.1", "DTS-HD MA", "English (FLAC)", "Lossless"] {
            assert!(is_stale(title, false), "{title}");
        }
        assert!(is_stale("Surround 7.1", true));
        assert!(!is_stale("Surround 7.1", false));
        for title in ["English", "Director’s Commentary", "Surround 5.1"] {
            assert!(!is_stale(title, true), "{title}");
        }
    }
}
