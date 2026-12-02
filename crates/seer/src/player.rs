//! Plays a video or audio file for the preview with AVFoundation. The
//! system decodes (in hardware where it can) and plays the sound; each
//! video frame comes out as a pixel buffer that GPUI draws itself, so the
//! picture sits in Seer's own view rather than in a native one.
//!
//! AVFoundation reads MP4, MOV, M4V, M4A, MP3, WAV, AIFF, FLAC, AC-3 and
//! the like. Matroska, AVI and other containers it doesn't know report
//! [`Status::Failed`]; the preview shows their frames instead.
//!
//! Main thread only.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread as _, MainThreadMarker};
use objc2_av_foundation::{
    AVPlayer, AVPlayerActionAtItemEnd, AVPlayerItem, AVPlayerItemStatus, AVPlayerItemVideoOutput,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::CMTime;
use objc2_core_video::{
    CVPixelBuffer, kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
use std::cell::Cell;
use std::path::Path;

/// Whether the file can be played yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Loading,
    Ready,
    Failed,
}

pub struct Player {
    player: Retained<AVPlayer>,
    item: Retained<AVPlayerItem>,
    /// Frames for drawing. None for audio.
    output: Option<Retained<AVPlayerItemVideoOutput>>,
    /// The frame on screen, kept until a newer one is ready.
    frame: Option<CFRetained<CVPixelBuffer>>,
    /// A seek has been asked for and its frame isn't out yet.
    seeking: Cell<bool>,
}

impl Player {
    /// Starts loading `path`. With `video`, frames are made for drawing.
    /// `None` off the main thread.
    pub fn open(path: &Path, video: bool) -> Option<Player> {
        let mtm = MainThreadMarker::new()?;
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        // SAFETY: plain AVFoundation calls on the main thread, with
        // arguments that are valid objects.
        unsafe {
            let item = AVPlayerItem::playerItemWithURL(&url, mtm);
            let output = video.then(|| {
                let attributes = frame_attributes();
                let output = AVPlayerItemVideoOutput::initWithPixelBufferAttributes(
                    AVPlayerItemVideoOutput::alloc(),
                    Some(&attributes),
                );
                item.addOutput(&output);
                output
            });
            let player = AVPlayer::playerWithPlayerItem(Some(&item), mtm);
            player.setActionAtItemEnd(AVPlayerActionAtItemEnd::Pause);
            Some(Player {
                player,
                item,
                output,
                frame: None,
                seeking: Cell::new(false),
            })
        }
    }

    pub fn status(&self) -> Status {
        // SAFETY: reading a property of a live item.
        match unsafe { self.item.status() } {
            AVPlayerItemStatus::ReadyToPlay => Status::Ready,
            AVPlayerItemStatus::Failed => Status::Failed,
            _ => Status::Loading,
        }
    }

    pub fn playing(&self) -> bool {
        // SAFETY: reading a property of a live player.
        unsafe { self.player.rate() != 0. }
    }

    /// Plays from where it is, or from the start once it has ended.
    pub fn play(&self) {
        if let Some(duration) = self.duration()
            && self.position() >= duration - END_SLACK
        {
            self.seek(0.);
        }
        // SAFETY: a plain call on a live player.
        unsafe { self.player.play() }
    }

    pub fn pause(&self) {
        // SAFETY: a plain call on a live player.
        unsafe { self.player.pause() }
    }

    pub fn toggle(&self) {
        match self.playing() {
            true => self.pause(),
            false => self.play(),
        }
    }

    /// Seconds from the start.
    pub fn position(&self) -> f64 {
        // SAFETY: reading the time of a live item.
        seconds(unsafe { self.item.currentTime() }).unwrap_or(0.)
    }

    /// Seconds in all, once it is known.
    pub fn duration(&self) -> Option<f64> {
        // SAFETY: reading the duration of a live item.
        seconds(unsafe { self.item.duration() }).filter(|d| *d > 0.)
    }

    /// True when a video frame newer than the one last taken is ready.
    pub fn has_new_frame(&self) -> bool {
        // SAFETY: asking a live output about the item's own time.
        self.output.as_ref().is_some_and(|output| unsafe {
            output.hasNewPixelBufferForItemTime(self.item.currentTime())
        })
    }

    /// True between a seek in a video and its first frame, so a paused
    /// video still shows where it was moved to.
    pub fn awaiting_frame(&self) -> bool {
        self.seeking.get()
    }

    /// Jumps to `to` seconds, to the frame rather than the nearest key
    /// frame, so a scrubbed position is where it was put.
    pub fn seek(&self, to: f64) {
        let to = to.clamp(0., self.duration().unwrap_or(0.));
        self.seeking.set(self.output.is_some());
        // SAFETY: CMTime values made by Core Media, on a live player.
        unsafe {
            let zero = CMTime::with_seconds(0., TIMESCALE);
            self.player.seekToTime_toleranceBefore_toleranceAfter(
                CMTime::with_seconds(to, TIMESCALE),
                zero,
                zero,
            );
        }
    }

    /// The frame for now: a new one when the video has moved on, else the
    /// last one. `None` for audio, and until the first frame is decoded.
    pub fn frame(&mut self) -> Option<CFRetained<CVPixelBuffer>> {
        if let Some(output) = &self.output {
            // SAFETY: asking a live output for the frame at the item's own
            // time; the copy is handed over retained.
            unsafe {
                let now = self.item.currentTime();
                if output.hasNewPixelBufferForItemTime(now)
                    && let Some(buffer) = output
                        .copyPixelBufferForItemTime_itemTimeForDisplay(now, std::ptr::null_mut())
                {
                    self.seeking.set(false);
                    let raw = Retained::into_raw(buffer);
                    self.frame = std::ptr::NonNull::new(raw).map(|p| CFRetained::from_raw(p));
                }
            }
        }
        self.frame.clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // Silence at once: a preview that closes must not keep playing.
        // SAFETY: plain calls on a live player.
        unsafe {
            self.player.pause();
            self.player.replaceCurrentItemWithPlayerItem(None);
        }
    }
}

/// How close to the end counts as having ended, in seconds.
const END_SLACK: f64 = 0.05;
/// Ticks per second for the times handed to AVFoundation.
const TIMESCALE: i32 = 600;

fn seconds(time: CMTime) -> Option<f64> {
    // SAFETY: a pure Core Media function on a value.
    let seconds = unsafe { time.seconds() };
    seconds.is_finite().then_some(seconds)
}

/// Frames in the one layout GPUI's surface draws: 8-bit Y′CbCr in two
/// planes, full range, that Metal can read without a copy.
fn frame_attributes() -> Retained<NSDictionary<NSString, AnyObject>> {
    // SAFETY: Core Video's key constants are always set, and a CFString is
    // toll-free bridged to NSString, so the casts are of like to like.
    let (format, metal) = unsafe {
        (
            &*(kCVPixelBufferPixelFormatTypeKey as *const _ as *const NSString),
            &*(kCVPixelBufferMetalCompatibilityKey as *const _ as *const NSString),
        )
    };
    let format_value = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
    let metal_value = NSNumber::new_bool(true);
    NSDictionary::from_slices(
        &[format, metal],
        &[format_value.as_ref() as &AnyObject, metal_value.as_ref()],
    )
}
