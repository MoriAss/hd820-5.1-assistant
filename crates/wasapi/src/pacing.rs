//! Render poll pacing without changing the system timer resolution.
use std::{
    marker::PhantomData,
    rc::Rc,
    thread,
    time::{Duration, Instant},
};

use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, SYNCHRONIZATION_SYNCHRONIZE, TIMER_MODIFY_STATE,
    },
};

struct Timer(HANDLE);

impl Drop for Timer {
    fn drop(&mut self) {
        // Private one-shot timer. No APC, shared handles, or other waiters.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// One reusable, thread-local high-resolution timer for short render polls.
/// Unsupported Windows builds, failed timers and timeouts permanently fall
/// back to ordinary thread sleep for the lifetime of this instance.
pub struct OutputPacer {
    timer: Option<Timer>,
    _thread: PhantomData<Rc<()>>,
}

impl Default for OutputPacer {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputPacer {
    pub fn new() -> Self {
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_MODIFY_STATE.0 | SYNCHRONIZATION_SYNCHRONIZE.0,
            )
        }
        .ok()
        .map(Timer);
        Self {
            timer,
            _thread: PhantomData,
        }
    }

    pub fn high_resolution(&self) -> bool {
        self.timer.is_some()
    }

    /// Wait one render polling interval. A zero interval returns immediately.
    /// Clamp accidental long delays so the worker can still observe shutdown.
    pub fn wait(&mut self, milliseconds: u32) {
        let ms = milliseconds.min(100);
        if ms == 0 {
            return;
        }
        let interval = Duration::from_millis(u64::from(ms));
        let Some(timer) = &self.timer else {
            thread::sleep(interval);
            return;
        };
        // Negative values are relative deadlines, in 100 ns units. No period,
        // completion callback or resume-from-sleep request is installed.
        let due = -10_000 * i64::from(ms);
        let started = Instant::now();
        if unsafe { SetWaitableTimer(timer.0, &due, 0, None, None, false) }.is_ok() {
            match unsafe { WaitForSingleObject(timer.0, ms + 8) } {
                WAIT_OBJECT_0 => return,
                WAIT_TIMEOUT => {
                    // The timeout has already consumed the entire interval.
                    self.timer = None;
                    return;
                }
                _ => {}
            }
        }
        // A failed wait can return immediately or after a partial delay.
        // Don't pay for a second complete interval, or retry a broken handle.
        self.timer = None;
        let remaining = interval.saturating_sub(started.elapsed());
        if !remaining.is_zero() {
            thread::sleep(remaining);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reusable_and_fallback_timers_make_progress() {
        let mut pacer = OutputPacer::new();
        let high_resolution = pacer.high_resolution();
        pacer.wait(0);
        assert_eq!(pacer.high_resolution(), high_resolution);
        for pass in 0..2 {
            if pass == 1 {
                pacer.timer = None;
            }
            let start = Instant::now();
            for _ in 0..8 {
                pacer.wait(2);
            }
            // Allow timer rounding and scheduler preemption on busy hosts.
            assert!(start.elapsed() >= Duration::from_millis(8));
        }
        assert!(!pacer.high_resolution());
    }

    #[test]
    #[ignore = "manual timer statistics, no sound device required"]
    fn output_timer_statistics() {
        let mut pacer = OutputPacer::new();
        for ms in [1, 2] {
            let mut samples = [0; 256];
            let initial = pacer.high_resolution();
            for sample in &mut samples {
                let start = Instant::now();
                pacer.wait(ms);
                *sample = start.elapsed().as_micros();
            }
            samples.sort_unstable();
            eprintln!(
                "delay={ms}ms high_resolution={initial}->{} n=256 p50={}us p95={}us p99={}us max={}us",
                pacer.high_resolution(),
                samples[127],
                samples[243],
                samples[253],
                samples[255]
            );
        }
    }
}
