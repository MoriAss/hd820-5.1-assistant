use crate::{check_pcm, clean, CHANNELS, SAMPLE_RATE};

const LIMIT: f64 = 5000.0;
const PPM: f64 = 1_000_000.0;
const SLEW_PER_FRAME: f64 = 500.0 / (PPM * SAMPLE_RATE as f64);

/// Drift correction between the capture and render clocks. The controller
/// regulates buffer depth in PCM frames. Phase survives packet boundaries.
pub struct ClockSync {
    previous: [f32; CHANNELS],
    phase: f64,
    step: f64,
    ready: bool,
    filtered: f64,
    integral: f64,
    target: f64,
    input_frames: u64,
    output_frames: u64,
}

impl Default for ClockSync {
    fn default() -> Self {
        Self {
            previous: [0.0; CHANNELS],
            phase: 0.0,
            step: 1.0,
            ready: false,
            filtered: 0.0,
            integral: 0.0,
            target: 0.0,
            input_frames: 0,
            output_frames: 0,
        }
    }
}

impl ClockSync {
    pub fn correction_ppm(&self) -> f64 {
        (self.step - 1.0) * PPM
    }
    pub fn target_ppm(&self) -> f64 {
        self.target
    }
    pub fn filtered_frames(&self) -> f64 {
        self.filtered
    }
    pub fn input_frames(&self) -> u64 {
        self.input_frames
    }
    pub fn output_frames(&self) -> u64 {
        self.output_frames
    }

    pub fn reset_controller(&mut self) {
        self.ready = false;
        self.integral = 0.0;
        self.target = 0.0;
    }

    /// Positive correction shortens an overfilled queue. Ignore missing
    /// telemetry and cap the integration period after scheduler stalls.
    pub fn update_buffer(&mut self, buffered_frames: f64, target_frames: f64, dt: f64) {
        if !buffered_frames.is_finite()
            || !target_frames.is_finite()
            || !dt.is_finite()
            || target_frames < 0.0
            || dt <= 0.0
        {
            return;
        }
        let dt = dt.min(1.0);
        if !self.ready {
            self.filtered = buffered_frames;
            self.ready = true;
        }
        self.filtered += (1.0 - (-dt / 0.75).exp()) * (buffered_frames - self.filtered);
        let error = self.filtered - target_frames;
        let next = (self.integral + error * 0.25 * dt).clamp(-LIMIT, LIMIT);
        let proposed = 4.0 * error + next;
        // Freeze integration at saturation unless it is unwinding.
        if proposed.abs() <= LIMIT || proposed * error < 0.0 {
            self.integral = next;
        }
        self.target = (4.0 * error + self.integral).clamp(-LIMIT, LIMIT);
    }

    pub fn max_output_samples(samples: usize) -> usize {
        if samples == 0 {
            return 0;
        }
        let frames = (samples / CHANNELS) as f64;
        let upper = ((frames + 2.0) / (1.0 - LIMIT / PPM)).ceil() as usize;
        (upper + 2).saturating_mul(CHANNELS)
    }

    /// Resample complete input frames into caller-owned memory. Return the
    /// valid interleaved sample count, which may be zero for a short packet.
    pub fn process(&mut self, samples: &[f32], out: &mut [f32]) -> Result<usize, String> {
        check_pcm(samples)?;
        if samples.is_empty() {
            return Ok(0);
        }
        let unity = self.phase == 0.0 && self.step == 1.0 && self.target == 0.0;
        let needed = if unity {
            samples.len()
        } else {
            Self::max_output_samples(samples.len())
        };
        if out.len() < needed {
            return Err("时钟校准输出缓冲区不足".into());
        }
        let frames = samples.len() / CHANNELS;
        let written = if unity {
            for (dst, &src) in out.iter_mut().zip(samples) {
                *dst = clean(src);
            }
            frames
        } else {
            let desired = 1.0 + self.target / PPM;
            let mut n = 0;
            while self.phase <= (frames - 1) as f64 {
                // A negative phase references the previous packet's final
                // frame. Defer interpolation until both endpoints are known.
                let left = self.phase.floor() as isize;
                let frac = self.phase - left as f64;
                let right = (left + 1) as usize;
                if frac > 0.0 && right >= frames {
                    break;
                }
                for ch in 0..CHANNELS {
                    let a = if left < 0 {
                        self.previous[ch]
                    } else {
                        clean(samples[left as usize * CHANNELS + ch])
                    };
                    let b = if frac == 0.0 {
                        a
                    } else {
                        clean(samples[right * CHANNELS + ch])
                    };
                    out[n * CHANNELS + ch] =
                        (f64::from(a) + (f64::from(b) - f64::from(a)) * frac) as f32;
                }
                n += 1;
                self.step += (desired - self.step).clamp(-SLEW_PER_FRAME, SLEW_PER_FRAME);
                self.phase += self.step;
            }
            self.phase -= frames as f64;
            n
        };
        for (dst, &src) in self
            .previous
            .iter_mut()
            .zip(&samples[samples.len() - CHANNELS..])
        {
            *dst = clean(src);
        }
        self.input_frames += frames as u64;
        self.output_frames += written as u64;
        Ok(written * CHANNELS)
    }
}
