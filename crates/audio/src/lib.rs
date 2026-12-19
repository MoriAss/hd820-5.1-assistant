//! Device-independent, 48 kHz interleaved PCM and IEC 61937 transport.
//! A capture thread owns the DSP state and its reusable workspaces. Only the
//! encoder crosses threads. Starting the encoder never opens an audio device.

#![forbid(unsafe_code)]

mod clock;
mod dsp;
mod encoder;

pub use clock::ClockSync;
pub use dsp::{map_pcm, BassManager, BassStats, ChannelMeter, MeterSnapshot};
pub use encoder::{validate_burst, Encoder, EncoderStats};

pub const CHANNELS: usize = 6;
pub const SAMPLE_RATE: usize = 48_000;
pub const FRAMES_PER_BURST: usize = 1536;
pub const BURST_BYTES: usize = FRAMES_PER_BURST * 4;

fn check_pcm(samples: &[f32]) -> Result<(), String> {
    if !samples.len().is_multiple_of(CHANNELS) {
        return Err("需要完整的六声道交错 PCM 帧".into());
    }
    Ok(())
}

fn clean(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}
