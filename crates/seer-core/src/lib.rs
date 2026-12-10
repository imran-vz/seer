//! Seer's engine: file listing, media probing, bitrate analysis, caching,
//! previews, rewriting and re-encoding files (in a worker process of their
//! own), and Android devices over USB.
//!
//! Nothing here knows about the UI. Every function is synchronous and safe to
//! call from a background thread.

pub mod audio;
pub mod bitrate;
pub mod cache;
pub mod cleanup;
pub mod fingerprint;
pub mod format;
pub mod frames;
pub mod fs;
pub mod highlight;
pub mod job;
pub mod mtp;
pub mod naming;
pub mod preview;
pub mod priority;
pub mod probe;
pub mod queue;
pub mod recommend;
pub mod reencode;
pub mod remux;
pub mod titles;
pub mod transcode;
pub mod transfer;
pub mod volume;
pub mod worker;

/// Must be called once before any probing.
pub fn init() -> anyhow::Result<()> {
    ffmpeg_the_third::init()?;
    ffmpeg_the_third::util::log::set_level(ffmpeg_the_third::util::log::Level::Fatal);
    Ok(())
}
