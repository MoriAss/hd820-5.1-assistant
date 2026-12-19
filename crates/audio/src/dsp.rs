use crate::{check_pcm, clean, CHANNELS, SAMPLE_RATE};
use std::time::{Duration, Instant};

/// Map whole WASAPI frames to FL, FR, FC, LFE, BL, BR. Returns the number
/// of valid output samples. Pass only the captured portion of the input.
pub fn map_pcm(
    bytes: &[u8],
    channels: u16,
    mask: u32,
    bits: u16,
    float: bool,
    gain: f32,
    out: &mut [f32],
) -> Result<usize, String> {
    if !matches!((channels, mask), (6, 0x3F | 0x60F) | (8, 0x63F)) {
        return Err("仅支持标准 5.1（0x3F/0x60F）或 7.1（0x63F）声道布局".into());
    }
    if !matches!((bits, float), (16 | 24 | 32, false) | (32, true)) {
        return Err("仅支持 16/24/32 位整数或 32 位浮点 PCM".into());
    }
    let width = usize::from(bits) / 8;
    let frames = bytes.chunks_exact(usize::from(channels) * width);
    let count = frames.len() * CHANNELS;
    if !frames.remainder().is_empty() || count > out.len() {
        return Err("PCM 帧不完整，或映射缓冲区不足".into());
    }
    if !gain.is_finite() {
        out[..count].fill(0.0);
        return Ok(count);
    }
    for (src, dst) in frames.zip(out.as_chunks_mut::<CHANNELS>().0) {
        let read = |ch: usize| {
            let s = &src[ch * width..];
            let v = match width {
                2 => i16::from_le_bytes([s[0], s[1]]) as f32 / 32_768.0,
                // Left-justify packed 24-bit samples for sign extension.
                3 => i32::from_le_bytes([0, s[0], s[1], s[2]]) as f32 / 2_147_483_648.0,
                _ if float => clean(f32::from_le_bytes([s[0], s[1], s[2], s[3]])),
                _ => i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0,
            };
            f64::from(v)
        };
        for (ch, sample) in dst.iter_mut().enumerate() {
            let mut value = read(ch);
            if channels == 8 && ch >= 4 {
                value = (value + read(ch + 2)) * 0.5;
            }
            *sample = (value * f64::from(gain)).clamp(-1.0, 1.0) as f32;
        }
    }
    Ok(count)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BassStats {
    pub mixed_frames: u64,
    pub clipped_samples: u64,
    pub invalid_samples: u64,
    pub last_added_bass_peak: f64,
    pub last_output_lfe_peak: f64,
    pub added_bass_peak: f64,
    pub output_lfe_peak: f64,
    pub smoothed_level: f64,
}

struct LowPass {
    b0: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl LowPass {
    fn new(q: f64) -> Self {
        let omega = std::f64::consts::TAU * 80.0 / SAMPLE_RATE as f64;
        let alpha = omega.sin() / (2.0 * q);
        Self {
            b0: (1.0 - omega.cos()) / (2.0 * (1.0 + alpha)),
            a1: -2.0 * omega.cos() / (1.0 + alpha),
            a2: (1.0 - alpha) / (1.0 + alpha),
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        // Avoid denormal feedback after long digital silence.
        fn flush(v: f64) -> f64 {
            if v.abs() < 1e-30 {
                0.0
            } else {
                v
            }
        }
        let y = flush(self.b0 * x + self.z1);
        self.z1 = flush(2.0 * self.b0 * x - self.a1 * y + self.z2);
        self.z2 = flush(self.b0 * x - self.a2 * y);
        y
    }
}

/// Optional 80 Hz fourth-order Butterworth bass supplement. Native LFE is
/// retained. The five main channels are always read-only.
pub struct BassManager {
    first: LowPass,
    second: LowPass,
    smoothing: f64,
    stats: BassStats,
}

impl Default for BassManager {
    fn default() -> Self {
        Self {
            first: LowPass::new(0.5411961),
            second: LowPass::new(1.30656296),
            smoothing: 1.0 - (-1.0 / (0.050 * SAMPLE_RATE as f64)).exp(),
            stats: BassStats::default(),
        }
    }
}

impl BassManager {
    pub fn stats(&self) -> BassStats {
        self.stats
    }

    pub fn apply(&mut self, samples: &mut [f32], enabled: bool, level: f32) -> Result<(), String> {
        check_pcm(samples)?;
        let target = if enabled {
            f64::from(clean(level).clamp(0.0, 1.0))
        } else {
            0.0
        };
        let s = &mut self.stats;
        s.last_added_bass_peak = 0.0;
        s.last_output_lfe_peak = 0.0;
        for frame in samples.as_chunks_mut::<CHANNELS>().0 {
            let mut average = 0.0;
            for ch in [0, 1, 2, 4, 5] {
                if frame[ch].is_finite() {
                    average += f64::from(frame[ch]) * 0.2;
                } else {
                    s.invalid_samples += 1;
                }
            }
            // Keep the filter warm while bypassed. Smooth only the added bass.
            let low = self.second.process(self.first.process(average));
            s.smoothed_level += (target - s.smoothed_level) * self.smoothing;
            let native = frame[3];
            if target == 0.0 && s.smoothed_level <= 1e-7 {
                s.smoothed_level = 0.0;
                s.last_output_lfe_peak = s.last_output_lfe_peak.max(f64::from(clean(native)).abs());
                continue;
            }
            let bass = low * s.smoothed_level;
            s.invalid_samples += u64::from(!native.is_finite());
            let combined = f64::from(clean(native)) + bass;
            let limited = combined.clamp(-1.0, 1.0);
            s.clipped_samples += u64::from(limited != combined);
            if bass != 0.0 || !(-1.0..=1.0).contains(&native) {
                frame[3] = limited as f32;
            }
            s.mixed_frames += 1;
            s.last_added_bass_peak = s.last_added_bass_peak.max(bass.abs());
            s.last_output_lfe_peak = s.last_output_lfe_peak.max(limited.abs());
        }
        s.added_bass_peak = s.added_bass_peak.max(s.last_added_bass_peak);
        s.output_lfe_peak = s.output_lfe_peak.max(s.last_output_lfe_peak);
        Ok(())
    }
}

const FLOOR_DBFS: f32 = -72.0;
const WINDOW: usize = SAMPLE_RATE / 20;

#[derive(Clone, Copy, Debug)]
pub struct MeterSnapshot {
    pub peak_dbfs: [f32; CHANNELS],
    pub rms_dbfs: [f32; CHANNELS],
    pub recorded_at: Option<Instant>,
}

impl Default for MeterSnapshot {
    fn default() -> Self {
        Self {
            peak_dbfs: [FLOOR_DBFS; CHANNELS],
            rms_dbfs: [FLOOR_DBFS; CHANNELS],
            recorded_at: None,
        }
    }
}

impl MeterSnapshot {
    pub fn is_fresh(&self) -> bool {
        self.recorded_at
            .and_then(|t| Instant::now().checked_duration_since(t))
            .is_some_and(|age| age <= Duration::from_millis(500))
    }
}

#[derive(Default)]
pub struct ChannelMeter {
    frames: usize,
    peaks: [f64; CHANNELS],
    sums: [f64; CHANNELS],
}

impl ChannelMeter {
    /// Return the latest complete 50 ms window, retaining any partial window.
    pub fn process(&mut self, samples: &[f32]) -> Result<Option<MeterSnapshot>, String> {
        check_pcm(samples)?;
        let mut latest = None;
        for frame in samples.as_chunks::<CHANNELS>().0 {
            for (ch, &sample) in frame.iter().enumerate() {
                let value = f64::from(clean(sample));
                self.peaks[ch] = self.peaks[ch].max(value.abs());
                self.sums[ch] += value * value;
            }
            self.frames += 1;
            if self.frames == WINDOW {
                let db = |v: f64| ((20.0 * v.log10()) as f32).clamp(FLOOR_DBFS, 0.0);
                latest = Some(MeterSnapshot {
                    peak_dbfs: self.peaks.map(db),
                    rms_dbfs: self.sums.map(|sum| db((sum / WINDOW as f64).sqrt())),
                    recorded_at: Some(Instant::now()),
                });
                *self = Self::default();
            }
        }
        Ok(latest)
    }
}
