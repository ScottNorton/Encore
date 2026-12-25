//! Audio pipeline — mixer, resampler, PCM output, ALSA control, and subsystem.
//!
//! The mixer combines multiple audio sources (Spotify, Bluetooth, Wyoming TTS)
//! into a single stereo S32 stream at 48kHz. The PCM module writes to ALSA
//! hardware (hw:1) via direct ioctl for minimal latency.

/// Frames per second the DAC runs at, and with it the whole mixer.
pub const MIXER_RATE: u32 = 48_000;
/// Frames the mixer handles at a time. The sound card's DMA takes 2048 bytes at most.
pub const PERIOD_FRAMES: u32 = 256;
/// Periods the sound card holds. Together they are the time from the mixer to the ear.
pub const PERIODS: u32 = 16;

#[cfg(target_os = "linux")]
pub mod alsa_ctl;
#[cfg(target_os = "linux")]
pub mod capture;
pub mod feed;
pub mod level_test;
pub mod microphone;
pub mod mixer;
pub mod mute;
#[cfg(target_os = "linux")]
pub mod pcm;
pub mod polyphase;
pub mod resample;
#[cfg(target_os = "linux")]
pub mod subsystem;
