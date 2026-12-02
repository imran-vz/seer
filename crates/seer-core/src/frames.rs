//! Still pictures from media files, decoded in-process with libavcodec:
//! frames spread across a video the system can't play, and the cover art
//! stored in an audio file.
//!
//! A still is found by seeking to the key frame before its moment and
//! decoding forward to it, up to a limit, so files with few key frames
//! stay quick. A moment a little ahead of the last one is decoded to
//! without a seek, so a short clip gives distinct stills.

use anyhow::{Context as _, Result, bail};
use ff::format::stream::Disposition;
use ff::media::Type;
use ff::software::scaling;
use ffmpeg_the_third as ff;
use std::path::Path;

/// A decoded picture, BGRA in memory with no row padding.
#[derive(Debug, Clone)]
pub struct Still {
    /// Seconds from the start. Zero for cover art.
    pub at: f64,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Decodes `count` stills spread evenly across the video at `path`, each
/// `width` pixels wide and as tall as the picture's shape says, and hands
/// each to `each` as it is ready. `each` returns false to stop early.
pub fn stills(
    path: &Path,
    count: usize,
    width: u32,
    mut each: impl FnMut(Still) -> bool,
) -> Result<()> {
    let mut input = ff::format::input(path).context("could not read the file")?;
    let stream = input
        .streams()
        .filter(|s| s.parameters().medium() == Type::Video)
        .find(|s| !s.disposition().contains(Disposition::ATTACHED_PIC))
        .context("there is no video")?;
    let index = stream.index();
    let time_base = f64::from(stream.time_base());
    let mut decoder = decoder(&stream)?;
    let duration = crate::probe::seconds(input.duration());
    // SAFETY: reading a plain field of the open format context.
    let start = crate::probe::seconds(unsafe { (*input.as_ptr()).start_time });
    let count = if duration > 0. { count.max(1) } else { 1 };
    // Where the decoder is: the file's start until a frame comes out.
    let mut at_now = start;
    let mut last_shown: Option<f64> = None;
    for i in 0..count {
        let at = start + duration * (i as f64 + 0.5) / count as f64;
        // A moment a little ahead is reached sooner by decoding on than by
        // seeking, which may land on a key frame further back.
        if !(at >= at_now && at - at_now <= DECODE_ON) {
            let ts = (at * f64::from(ff::ffi::AV_TIME_BASE)) as i64;
            // A file that can't seek still gives the stills found so far.
            if input.seek(ts, ..=ts).is_err() {
                break;
            }
            decoder.flush();
        }
        let Some((frame, shown)) = frame_at(&mut input, index, &mut decoder, at, time_base)? else {
            break;
        };
        at_now = shown;
        // Key frames too far apart give the same picture twice; once is
        // enough.
        if last_shown.is_some_and(|last| shown <= last) {
            continue;
        }
        last_shown = Some(shown);
        let still = scale(&frame, width, aspect(&decoder))?;
        if !each(Still {
            at: (shown - start).max(0.),
            ..still
        }) {
            break;
        }
    }
    Ok(())
}

/// Seconds ahead of the decoder within which a moment is decoded to rather
/// than sought.
const DECODE_ON: f64 = 10.;

/// Frames decoded past a key frame to reach a moment; beyond this the
/// nearest one so far stands in, so a sparse 4K file stays quick.
const FRAMES_PAST_KEY: usize = 300;

/// Decodes from the key frame the input was sought to, up to the frame at
/// `at` seconds, and gives it with its own time.
fn frame_at(
    input: &mut ff::format::context::Input,
    index: usize,
    decoder: &mut ff::decoder::Video,
    at: f64,
    time_base: f64,
) -> Result<Option<(ff::frame::Video, f64)>> {
    let mut frame = ff::frame::Video::empty();
    let mut kept = ff::frame::Video::empty();
    let mut kept_at: Option<f64> = None;
    let mut decoded = 0;
    // The frame just decoded becomes the one kept by a swap, not a copy:
    // the decoder clears a frame before it fills it, so the old one's
    // buffer simply goes back.
    let mut take = |frame: &mut ff::frame::Video, kept: &mut ff::frame::Video| {
        let time = frame.timestamp().map_or(at, |t| t as f64 * time_base);
        decoded += 1;
        std::mem::swap(frame, kept);
        kept_at = Some(time);
        time >= at || decoded > FRAMES_PAST_KEY
    };
    'decode: {
        for item in input.packets() {
            let Ok((stream, packet)) = item else {
                break;
            };
            if stream.index() != index {
                continue;
            }
            // A damaged packet is skipped; the next one may be fine.
            if decoder.send_packet(&packet).is_err() {
                continue;
            }
            while decoder.receive_frame(&mut frame).is_ok() {
                if take(&mut frame, &mut kept) {
                    break 'decode;
                }
            }
        }
        // The decoder may still hold frames for the last packets.
        decoder.send_eof().ok();
        while decoder.receive_frame(&mut frame).is_ok() {
            if take(&mut frame, &mut kept) {
                break;
            }
        }
    }
    Ok(kept_at.map(|time| (kept, time)))
}

/// The cover art stored in the media file at `path`, `width` pixels wide.
/// `None` when it has none.
pub fn cover(path: &Path, width: u32) -> Result<Option<Still>> {
    let mut input = ff::format::input(path).context("could not read the file")?;
    let Some(stream) = input
        .streams()
        .find(|s| s.disposition().contains(Disposition::ATTACHED_PIC))
    else {
        return Ok(None);
    };
    let index = stream.index();
    let mut decoder = decoder(&stream)?;
    // The first frame that comes out, whatever its time.
    match frame_at(&mut input, index, &mut decoder, f64::NEG_INFINITY, 1.)? {
        Some((frame, _)) => Ok(Some(scale(&frame, width, aspect(&decoder))?)),
        None => Ok(None),
    }
}

/// A decoder for `stream` that uses every core, so decoding on from a key
/// frame is quick even for 4K.
fn decoder(stream: &ff::format::stream::Stream) -> Result<ff::decoder::Video> {
    let mut context = ff::codec::context::Context::from_parameters(stream.parameters())?;
    context.set_threading(ff::codec::threading::Config::kind(
        ff::codec::threading::Type::Frame,
    ));
    Ok(context.decoder().video()?)
}

/// Width over height of a pixel, from the stream's sample aspect ratio.
fn aspect(decoder: &ff::decoder::Video) -> f64 {
    let sar = decoder.aspect_ratio();
    match (sar.numerator(), sar.denominator()) {
        (n, d) if n > 0 && d > 0 => f64::from(n) / f64::from(d),
        _ => 1.,
    }
}

fn scale(frame: &ff::frame::Video, width: u32, pixel_aspect: f64) -> Result<Still> {
    let (w, h) = (frame.width(), frame.height());
    if w == 0 || h == 0 {
        bail!("the picture is empty");
    }
    let shown = f64::from(w) * pixel_aspect;
    let width = width.max(2) & !1;
    let height = ((f64::from(width) * f64::from(h) / shown).round() as u32).max(2) & !1;
    let mut scaler = scaling::Context::get(
        frame.format(),
        w,
        h,
        ff::format::Pixel::BGRA,
        width,
        height,
        scaling::Flags::BICUBIC,
    )?;
    let mut out = ff::frame::Video::empty();
    scaler.run(frame, &mut out)?;
    let stride = out.stride(0);
    let row = width as usize * 4;
    let data = out.data(0);
    let bgra = (0..height as usize)
        .flat_map(|y| &data[y * stride..y * stride + row])
        .copied()
        .collect();
    Ok(Still {
        at: 0.,
        width,
        height,
        bgra,
    })
}
