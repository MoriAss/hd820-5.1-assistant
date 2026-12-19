//! Bounded, per-session incident history. The render thread only submits
//! numbers. The supervisor owns all history, strings, serialization and I/O.
use crate::{config, engine::Stats};
use hd820_audio::EncoderStats;
use serde::Serialize;
use std::{
    collections::VecDeque,
    fs,
    io::{self, Write},
    path::Path,
    sync::mpsc::{sync_channel, Receiver, SyncSender},
    time::Instant,
};

const CAPACITY: usize = 1024;
const BEFORE: u64 = 1000;
const AFTER: u64 = 500;
const LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Default, Serialize)]
pub struct Sample {
    ms: u64,
    fps: bool,
    high_resolution: bool,
    output_gap_ms: u64,
    pad_before: u32,
    pad_after: u32,
    threshold: u32,
    capture_gap_ms: u64,
    capture_delays: u64,
    capture_age_ms: Option<u64>,
    input_above_minus60_dbfs: Option<bool>,
    wake_timeouts: u64,
    discontinuities: u64,
    captured: u64,
    pcm_queued: u64,
    pcm_writing: u64,
    pcm_in_encoder: u64,
    encoded: u64,
    pending: u64,
    audio_written: u64,
    pipe_us: u64,
    max_pipe_us: u64,
    burst_gap_us: u64,
    max_burst_gap_us: u64,
    pipe_stalls: u64,
    burst_stalls: u64,
    underruns: u64,
    empty: u64,
    pcm_dropped: u64,
    ac3_dropped: u64,
    overflows: u64,
    buffer_ms: f32,
    ppm: f32,
    missed_samples: u64,
}
pub struct Source {
    start: Instant,
    tx: SyncSender<Sample>,
}
impl Source {
    pub fn publish(&self, s: &mut Stats, e: EncoderStats, fps: bool, before: u32, gap: u64) {
        let now = Instant::now();
        let sample = Sample {
            ms: now.duration_since(self.start).as_millis() as u64,
            fps,
            high_resolution: s.high_resolution,
            output_gap_ms: gap,
            pad_before: before,
            pad_after: s.pad,
            threshold: s.threshold,
            capture_gap_ms: s.last_in_gap,
            capture_delays: s.capture_delays,
            input_above_minus60_dbfs: s
                .meter
                .is_fresh()
                .then(|| s.meter.peak_dbfs.iter().any(|v| *v > -60.)),
            capture_age_ms: s
                .last_capture
                .map(|t| now.duration_since(t).as_millis() as u64),
            wake_timeouts: s.timeouts,
            discontinuities: s.discontinuities,
            captured: s.captured,
            pcm_queued: e.queued_frames,
            pcm_writing: e.in_flight_frames,
            pcm_in_encoder: e.pipe_backlog_frames,
            encoded: e.encoded_bursts,
            pending: e.pending_bursts,
            audio_written: s.real,
            pipe_us: e.last_pipe_us,
            max_pipe_us: e.max_pipe_us,
            burst_gap_us: e.last_burst_gap_us,
            max_burst_gap_us: e.max_burst_gap_us,
            pipe_stalls: e.pipe_stalls,
            burst_stalls: e.burst_stalls,
            underruns: s.underruns,
            empty: s.empty,
            pcm_dropped: e.dropped_input_frames,
            ac3_dropped: e.dropped_bursts,
            overflows: e.input_overflows,
            buffer_ms: s.buffer_ms as f32,
            ppm: s.ppm as f32,
            missed_samples: s.trace_missed,
        };
        if self.tx.try_send(sample).is_err() {
            s.trace_missed += 1;
        }
    }
}

#[derive(Serialize)]
struct Window {
    version: &'static str,
    unix_ms: u64,
    first_ms: u64,
    last_ms: u64,
    reasons: Vec<&'static str>,
    samples: Vec<Sample>,
}

#[derive(Default, Clone)]
pub struct Summary {
    pub saved: u64,
    pub failures: u64,
    pub latest: String,
}
pub struct Recorder {
    epoch: u64,
    rx: Receiver<Sample>,
    recent: VecDeque<Sample>,
    active: Option<Window>,
    pub summary: Summary,
}

pub fn pair(start: Instant) -> (Source, Recorder) {
    let (tx, rx) = sync_channel(CAPACITY);
    (
        Source { start, tx },
        Recorder {
            epoch: config::now().saturating_sub(start.elapsed().as_millis() as u64),
            rx,
            recent: VecDeque::with_capacity(192),
            active: None,
            summary: Summary::default(),
        },
    )
}

impl Recorder {
    fn mark(&mut self, ms: u64, reason: &'static str) {
        let w = self.active.get_or_insert_with(|| Window {
            version: env!("CARGO_PKG_VERSION"),
            unix_ms: self.epoch.saturating_add(ms),
            first_ms: ms,
            last_ms: ms,
            reasons: vec![],
            samples: self.recent.iter().copied().collect(),
        });
        w.last_ms = ms;
        if !w.reasons.contains(&reason) {
            w.reasons.push(reason)
        }
    }

    fn observe(&mut self, root: &Path, s: Sample) {
        // Bound the coalescing period even during continuous losses.
        if self.active.as_ref().is_some_and(|w| {
            s.ms > w.last_ms + AFTER || s.ms >= w.first_ms + 2000 || w.samples.len() >= 512
        }) {
            self.flush(root);
        }
        let prior = self.recent.back().copied();
        while self.recent.front().is_some_and(|p| p.ms + BEFORE < s.ms) {
            self.recent.pop_front();
        }
        // The very first WASAPI packet commonly reports a discontinuity.
        // Do not interpret prefill, process startup or EOF as playback loss.
        if let Some(p) = prior.filter(|p| p.audio_written > 0) {
            for (changed, reason) in [
                (s.underruns > p.underruns, "补静音"),
                (s.empty > p.empty, "输出耗尽"),
                (s.pcm_dropped > p.pcm_dropped, "PCM 丢帧"),
                (s.ac3_dropped > p.ac3_dropped, "AC3 丢包"),
                (s.overflows > p.overflows, "输入积压"),
                (s.output_gap_ms >= 14, "输出调度间隔过长"),
                (s.capture_delays > p.capture_delays, "采集调度间隔过长"),
                (s.discontinuities > p.discontinuities, "采集间断"),
                (s.wake_timeouts > p.wake_timeouts, "采集等待超时"),
                (s.pipe_stalls > p.pipe_stalls, "管道写入慢"),
                (s.burst_stalls > p.burst_stalls, "编码出包慢"),
                (s.missed_samples > p.missed_samples, "诊断采样丢失"),
            ] {
                if changed {
                    self.mark(s.ms, reason);
                }
            }
        }
        if let Some(w) = self.active.as_mut() {
            w.samples.push(s);
        }
        if self.recent.len() == 192 {
            self.recent.pop_front();
        }
        self.recent.push_back(s);
    }

    fn flush(&mut self, root: &Path) {
        let Some(w) = self.active.take() else { return };
        let summary = format!(
            "运行 {:.3} 秒时，{}",
            w.first_ms as f64 / 1000.,
            w.reasons.join("、")
        );
        self.summary.latest = match append(root, &w) {
            Ok(()) => {
                self.summary.saved += 1;
                summary
            }
            Err(e) => {
                self.summary.failures += 1;
                format!("{summary}（记录未保存，{e}）")
            }
        };
    }

    pub fn drain(&mut self, root: &Path) {
        for _ in 0..CAPACITY {
            let Ok(s) = self.rx.try_recv() else { break };
            self.observe(root, s);
        }
    }

    pub fn finish(&mut self, root: &Path, fault_at: Option<u64>) {
        self.drain(root);
        if let Some(ms) = fault_at {
            let last = self.recent.back().map_or(0, |p| p.ms);
            self.mark(ms.max(last), "会话故障");
        }
        self.flush(root)
    }
}

#[cfg(test)]
mod tests;

fn append(root: &Path, w: &Window) -> io::Result<()> {
    let mut line = serde_json::to_vec(w)?;
    line.push(b'\n');
    let dir = root.join("logs");
    fs::create_dir_all(&dir)?;
    let path = dir.join("incidents.jsonl");
    if path
        .metadata()
        .is_ok_and(|m| m.len() + line.len() as u64 > LIMIT)
    {
        fs::rename(&path, dir.join("incidents.previous.jsonl"))?;
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(&line)
}
