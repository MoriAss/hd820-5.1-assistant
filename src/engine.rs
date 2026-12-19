//! The UI never owns an audio interface. Every COM stream is created, used
//! and dropped on one worker. The session cannot finish before both return.
use crate::{
    config::{self, Settings},
    stability::{self, Progress, Reserve},
    trace, Result,
};
use hd820_audio::{
    self as dsp, BassManager, ChannelMeter, ClockSync, Encoder, EncoderStats, MeterSnapshot,
};
use hd820_wasapi as wa;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*},
        Arc, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
pub const SILENCE: &[u8; 6144] = include_bytes!("../assets/silence-ac3-640k.spdif");
pub const NAMES: [&str; 6] = [
    "左前 FL",
    "右前 FR",
    "中置 C",
    "低音 LFE",
    "左环绕 SL",
    "右环绕 SR",
];
pub const HZ: [f64; 6] = [440., 554., 659., 60., 784., 988.];
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}
pub fn ms(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}
pub fn pause(n: u64) {
    thread::sleep(Duration::from_millis(n))
}
#[derive(Clone, Debug)]
pub struct Fault {
    pub reason: String,
    pub retry: bool,
}
impl Fault {
    pub fn recover(s: impl Into<String>) -> Self {
        Self {
            reason: s.into(),
            retry: true,
        }
    }
}
impl From<String> for Fault {
    fn from(reason: String) -> Self {
        Self {
            reason,
            retry: false,
        }
    }
}
impl From<wa::Error> for Fault {
    fn from(e: wa::Error) -> Self {
        Self {
            reason: e.to_string(),
            retry: stability::transient(e.hr),
        }
    }
}
type AudioResult<T> = std::result::Result<T, Fault>;

#[derive(Default, Clone)]
pub struct Stats {
    pub captured: u64,
    pub rendered: u64,
    pub real: u64,
    pub underruns: u64,
    pub empty: u64,
    pub discontinuities: u64,
    pub meter: MeterSnapshot,
    pub enc: EncoderStats,
    pub buffer_ms: f64,
    pub ppm: f64,
    pub threshold: u32,
    pub cap_info: String,
    pub out_info: String,
    pub pacing: String,
    pub channel: usize,
    pub bass: dsp::BassStats,
    pub pad: u32,
    pub max_out_gap: u64,
    pub max_in_gap: u64,
    pub timeouts: u64,
    pub protections: u64,
    pub late: u64,
    pub high_resolution: bool,
    pub pipe_schedule: [String; 2],
    pub last_in_gap: u64,
    pub last_capture: Option<Instant>,
    pub capture_delays: u64,
    pub trace_missed: u64,
    pub incidents: trace::Summary,
}
impl Stats {
    pub fn sample(&self, t: u64) -> Progress {
        Progress {
            ms: t,
            counts: [
                self.captured,
                self.enc.encoded_bursts,
                self.rendered,
                self.enc.dropped_bursts,
                self.underruns,
                self.enc.dropped_input_frames,
            ],
        }
    }
    pub fn json(&self, elapsed: u64, phase: &str, error: Option<&str>) -> String {
        let e = self.enc;
        json!({
 "UpdatedUnixMs":config::now(),"Version":env!("CARGO_PKG_VERSION"),"Phase":phase,"Error":error,"AudioUptimeMs":elapsed,
 "CapturedFrames":self.captured,"EncodedBursts":e.encoded_bursts,"RenderedBursts":self.rendered,"AudioBurstsRendered":self.real,"Underruns":self.underruns,"DroppedBursts":e.dropped_bursts,"Discontinuities":self.discontinuities,
 "OutputEmptyEvents":self.empty,"LateBurstWaits":self.late,"MaxCaptureGapMs":self.max_in_gap,"MaxOutputGapMs":self.max_out_gap,
 "HighResolutionTimer":self.high_resolution,"EncoderThreadScheduling":self.pipe_schedule,
 "EncoderPipeWriteUs":e.last_pipe_us,"EncoderMaxPipeWriteUs":e.max_pipe_us,"EncoderPipeStalls":e.pipe_stalls,
 "EncoderBurstGapUs":e.last_burst_gap_us,"EncoderMaxBurstGapUs":e.max_burst_gap_us,"EncoderBurstStalls":e.burst_stalls,"EncoderBacklogFrames":e.pipe_backlog_frames,
 "CaptureDelays":self.capture_delays,"TraceMissedSamples":self.trace_missed,"IncidentWindows":self.incidents.saved,"IncidentWriteFailures":self.incidents.failures,"LatestIncident":self.incidents.latest,
 "ClockCorrectionPpm":self.ppm,"BufferedAudioMs":self.buffer_ms,"OutputPaddingMs":self.pad as f64/48.,"ReserveActivations":self.protections,"OutputRefillThresholdMs":self.threshold as f64/48.,
 "CapturePacing":self.pacing,"CaptureWakeTimeouts":self.timeouts,"CaptureInfo":self.cap_info,"OutputInfo":self.out_info,
 "InputOverflows":e.input_overflows,"DroppedInputFrames":e.dropped_input_frames,"PendingAc3Bursts":e.pending_bursts,"EncoderFirstBurstMs":e.first_burst_ms,"EncoderInputQueueMs":e.queued_frames as f64/48.,"EncoderMaxInputQueueMs":e.max_queued_frames as f64/48.,"AcceptedPcmFrames":e.accepted_frames,"EncoderInFlightInputMs":e.in_flight_frames as f64/48.,
 "MeterSnapshot":{"PeakDbfs":self.meter.peak_dbfs,"RmsDbfs":self.meter.rms_dbfs,"Fresh":self.meter.is_fresh()},
 "BassMixedFrames":self.bass.mixed_frames,"BassClippedSamples":self.bass.clipped_samples,"AddedBassPeak":self.bass.added_bass_peak,"OutputLfePeak":self.bass.output_lfe_peak
 }).to_string()
    }
}
#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    render_ready: AtomicBool,
    params: AtomicU32,
    stats: Mutex<Stats>,
    fault: Mutex<Option<Fault>>,
    trace: Option<trace::Source>,
    // A single 64-bit publication keeps padding and burst count consistent.
    clock: AtomicU64,
}
impl Shared {
    fn stopping(&self) -> bool {
        self.stop.load(Acquire)
    }
    fn update(&self, c: &Settings) {
        self.params.store(
            c.volume as u32
                | (c.bass as u32) << 8
                | (c.bass_enabled as u32) << 16
                | (c.fps as u32) << 17,
            Release,
        )
    }
    fn params(&self) -> (f32, f32, bool, bool) {
        let v = self.params.load(Acquire);
        (
            (v & 255) as f32 / 100.,
            ((v >> 8) & 255) as f32 / 100.,
            v & (1 << 16) != 0,
            v & (1 << 17) != 0,
        )
    }
    fn fail(&self, f: Fault) {
        lock(&self.fault).get_or_insert(f);
        self.stop.store(true, Release)
    }
    fn worker(&self, job: impl FnOnce() -> AudioResult<()>) {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)) {
            Ok(Ok(())) => (),
            Ok(Err(e)) => self.fail(e),
            Err(_) => self.fail(String::from("音频线程异常退出").into()),
        }
    }
}
fn live_encoder(path: &Path, shared: &Arc<Shared>) -> Result<Encoder> {
    let worker = shared.clone();
    Encoder::start_scheduled(path, shared.params().3, move || {
        let guard = wa::schedule_audio();
        let index = usize::from(thread::current().name() == Some("AC3 output"));
        lock(&worker.stats).pipe_schedule[index] = guard.status().to_owned();
        guard
    })
}
pub struct Session {
    shared: Arc<Shared>,
    recorder: trace::Recorder,
    join: Option<JoinHandle<()>>,
    pub start: Instant,
    pub test: bool,
}
impl Session {
    pub fn launch(
        c: &Settings,
        device: wa::Endpoint,
        exe: PathBuf,
        test: bool,
        audit: Option<PathBuf>,
    ) -> Result<Self> {
        dsp::validate_burst(SILENCE)?;
        let start = Instant::now();
        let (trace, recorder) = trace::pair(start);
        let shared = Arc::new(Shared {
            trace: Some(trace),
            ..Shared::default()
        });
        shared.update(c);
        let s = shared.clone();
        let src = c.source.clone();
        let out = device;
        let join = thread::Builder::new()
            .name("AC3 session".into())
            .spawn(move || {
                s.worker(|| {
                    if s.stopping() {
                        return Ok(());
                    }
                    let enc = live_encoder(&exe, &s)?;
                    // The scope joins even after a panic. No thread is detached on retry.
                    thread::scope(|scope| {
                        let writer = thread::Builder::new()
                            .name("SPDIF".into())
                            .spawn_scoped(scope, || s.worker(|| output(&s, &enc, &out, audit)));
                        if let Err(e) = writer {
                            s.fail(e.to_string().into());
                            return;
                        }
                        while !s.stopping() && !s.render_ready.load(Acquire) {
                            pause(1)
                        }
                        if !s.stopping() {
                            s.worker(|| {
                                if test {
                                    tones(&s, &enc)
                                } else {
                                    capture(&s, &enc, &src)
                                }
                            })
                        }
                        s.stop.store(true, Release);
                    });
                    let stopped = enc.stop(Duration::from_secs(3));
                    lock(&s.stats).enc = enc.stats();
                    stopped.map_err(Fault::from)
                })
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            shared,
            join: Some(join),
            start,
            recorder,
            test,
        })
    }
    pub fn snapshot(&self) -> Stats {
        let mut stats = lock(&self.shared.stats).clone();
        stats.incidents.clone_from(&self.recorder.summary);
        stats
    }
    pub fn drain_trace(&mut self, root: &Path) {
        self.recorder.drain(root);
    }
    pub fn finish_trace(&mut self, root: &Path, fault_at: Option<u64>) {
        self.recorder.finish(root, fault_at);
    }
    pub fn update(&self, c: &Settings) {
        self.shared.update(c)
    }
    pub fn fault(&self) -> Option<Fault> {
        lock(&self.shared.fault).clone()
    }
    pub fn cancel(&self) {
        self.shared.stop.store(true, Release)
    }
    pub fn ended(&mut self) -> bool {
        if self.join.as_ref().is_some_and(|j| !j.is_finished()) {
            return false;
        }
        if let Some(j) = self.join.take() {
            if j.join().is_err() {
                self.shared.fail(String::from("会话异常退出").into())
            }
        }
        true
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.cancel();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn output(s: &Shared, enc: &Encoder, id: &wa::Endpoint, audit: Option<PathBuf>) -> AudioResult<()> {
    output_to(s, enc, wa::Render::open_checked(id)?, audit)
}
trait Sink {
    fn capacity(&self) -> u32;
    fn info(&self) -> String;
    fn start(&mut self) -> wa::Result<()>;
    fn padding(&self) -> wa::Result<u32>;
    fn write(&mut self, b: &[u8]) -> wa::Result<()>;
}
impl Sink for wa::Render {
    fn capacity(&self) -> u32 {
        self.capacity
    }
    fn info(&self) -> String {
        format!(
            "AC3 5.1 · 640 kb/s · 48 kHz · 缓冲 {:.1} ms · 驱动 {:.1} ms · {}",
            self.capacity as f64 / 48.,
            self.latency_ms,
            self.scheduler
        )
    }
    fn start(&mut self) -> wa::Result<()> {
        wa::Render::start(self)
    }
    fn padding(&self) -> wa::Result<u32> {
        wa::Render::padding(self)
    }
    fn write(&mut self, b: &[u8]) -> wa::Result<()> {
        wa::Render::write(self, b)
    }
}
fn output_to(
    s: &Shared,
    enc: &Encoder,
    mut r: impl Sink,
    audit: Option<PathBuf>,
) -> AudioResult<()> {
    let cap = r.capacity();
    if !(1536..=0xffffff).contains(&cap) {
        return Err("缓冲区无法容纳完整 AC3 帧".to_string().into());
    }
    let info = r.info();
    let mut timer = wa::OutputPacer::new();
    let mut proof = Vec::with_capacity(if audit.is_some() { 6144 * 512 } else { 0 });
    let mut audio = 0u64;
    let prefill = if s.params().3 { 1 } else { cap / 1536 };
    for _ in 0..prefill {
        if s.stopping() {
            return Ok(());
        }
        r.write(SILENCE)?
    }
    s.clock.store((prefill * 1536) as u64, Release);
    if s.stopping() {
        return Ok(());
    }
    r.start()?;
    lock(&s.stats).out_info = info;
    s.render_ready.store(true, Release);
    let mut scratch = [0; 6144];
    let mut reserve = Reserve::default();
    let mut next_trace = 0;
    let start = Instant::now();
    let (mut prev, mut empty, mut waiting) = (0, false, false);
    let (mut writes, mut underruns, mut empties, mut late) = (0, 0, 0, 0);
    while !s.stopping() {
        let now = ms(start);
        let gap = now - prev;
        prev = now;
        let mut pad = r.padding()?;
        let before = pad;
        if pad > cap {
            return Err(Fault::recover("数字输出缓冲状态无效"));
        }
        s.clock.store((audio << 24) | pad as u64, Release);
        if audio > 0 && pad == 0 && !empty {
            empties += 1
        }
        empty = pad == 0;
        let fps = s.params().3;
        let threshold = reserve.threshold(now, gap, pad, cap, fps, audio > 0);
        while pad <= threshold && !s.stopping() {
            let found = enc.try_take(&mut scratch);
            if !found && audio > 0 && pad > 480 {
                if !waiting {
                    late += 1;
                    waiting = true
                }
                break;
            }
            waiting = false;
            let burst = if found { &scratch } else { SILENCE };
            r.write(burst)?;
            if found {
                audio += 1;
                if audit.is_some() && proof.len() < 6144 * 512 {
                    proof.extend_from_slice(burst)
                }
            } else if audio > 0 {
                underruns += 1
            }
            writes += 1;
            pad += 1536;
            s.clock.store((audio << 24) | pad as u64, Release);
            if fps {
                break;
            }
        }
        // Sample fresh pipe counters after writing to the device, without
        // nesting the encoder's input/output locks inside the state lock.
        let sample = s
            .trace
            .as_ref()
            .filter(|_| now >= next_trace || gap >= 8 || pad != before);
        let trace_data = sample.map(|sender| {
            next_trace = now + 10;
            (sender, enc.stats())
        });
        {
            let mut t = lock(&s.stats);
            t.rendered = writes;
            t.real = audio;
            t.pad = pad;
            t.underruns = underruns;
            t.empty = empties;
            t.late = late;
            t.max_out_gap = t.max_out_gap.max(gap);
            t.threshold = threshold;
            t.protections = reserve.activations;
            t.high_resolution = timer.high_resolution();
            if let Some((sender, e)) = trace_data {
                sender.publish(&mut t, e, fps, before, gap)
            }
        }
        let wait = if waiting && pad <= 960 && timer.high_resolution() {
            1
        } else {
            2
        };
        timer.wait(wait);
    }
    drop(r);
    if let Some(path) = audit {
        std::fs::write(path, proof).map_err(|e| e.to_string())?
    }
    Ok(())
}
fn capture(s: &Shared, enc: &Encoder, id: &str) -> AudioResult<()> {
    let mut c = wa::Capture::open(id)?;
    let f = c.format;
    let cap = c.capacity as usize;
    if !f.supported() || cap == 0 || cap > 480000 {
        return Err("采集格式或缓冲大小无效".to_string().into());
    }
    let mut bytes = vec![0; cap * f.block_align as usize];
    let mut pcm = vec![0.; cap * 6];
    let mut resampled = vec![0.; ClockSync::max_output_samples(pcm.len())];
    let mut bass = BassManager::default();
    let mut meter = ChannelMeter::default();
    let mut sync = ClockSync::default();
    if s.stopping() {
        return Ok(());
    }
    c.start()?;
    {
        let mut t = lock(&s.stats);
        t.cap_info = format!(
            "{} 声道 · {} Hz · {} bit · 0x{:X} · {}",
            f.channels, f.rate, f.bits, f.mask, c.scheduler
        );
        t.pacing.clone_from(&c.pacing)
    }
    let start = Instant::now();
    let mut last = 0;
    let mut prior = 0.;
    let mut ready: f64 = 3.;
    let mut markers = (0, 0, 0, s.params().3);
    while !s.stopping() {
        let now = ms(start);
        let gap = now - last;
        last = now;
        c.tick()?;
        while !s.stopping() {
            let Some(p) = c.read(&mut bytes)? else { break };
            let (gain, level, on, fps) = s.params();
            enc.set_fps(fps);
            let n = dsp::map_pcm(
                &bytes[..p.frames as usize * f.block_align as usize],
                f.channels,
                f.mask,
                f.bits,
                f.float,
                gain,
                &mut pcm,
            )?;
            let input = &mut pcm[..n];
            bass.apply(input, on, level)?;
            let level = meter.process(input)?;
            let e = enc.stats();
            let clk = s.clock.load(Acquire);
            let real = clk >> 24;
            let buffered = e.accepted_frames as f64
                - e.dropped_input_frames as f64
                - ((real + e.dropped_bursts) * 1536) as f64
                + (clk & 0xffffff) as f64;
            let time = start.elapsed().as_secs_f64();
            let dt = time - prior;
            prior = time;
            let changes = (
                e.dropped_input_frames,
                e.dropped_bursts,
                lock(&s.stats).underruns,
                fps,
            );
            if p.discontinuity || dt >= 0.25 || markers != changes {
                sync.reset_controller();
                ready = ready.max(time + 1.);
                markers = changes
            }
            if time >= ready
                && real > 0
                && (0.0..48000.).contains(&buffered)
                && dt > 0.
                && dt < 0.25
            {
                sync.update_buffer(buffered, if fps { 4608. } else { 7680. }, dt)
            }
            let n = sync.process(input, &mut resampled)?;
            enc.submit(&resampled[..n]).map_err(Fault::recover)?;
            let mut t = lock(&s.stats);
            t.captured += p.frames as u64;
            t.last_capture = Some(Instant::now());
            t.enc = e;
            t.discontinuities += u64::from(p.discontinuity);
            t.buffer_ms = buffered.max(0.) / 48.;
            t.ppm = sync.correction_ppm();
            t.bass = bass.stats();
            if let Some(m) = level {
                t.meter = m
            }
        }
        if let Some(e) = enc.error() {
            return Err(Fault::recover(e));
        }
        {
            let mut t = lock(&s.stats);
            t.max_in_gap = t.max_in_gap.max(gap);
            t.last_in_gap = gap;
            t.capture_delays += u64::from(gap >= 25);
            t.timeouts = c.wake_timeouts;
            if t.pacing != c.pacing {
                t.pacing.clone_from(&c.pacing)
            }
        }
        c.wait()?;
    }
    Ok(())
}

pub fn tone(data: &mut [f32], channel: usize, offset: usize, length: f64, amp: f32) {
    data.fill(0.);
    for (i, frame) in data.as_chunks_mut::<6>().0.iter_mut().enumerate() {
        let x = (offset + i) as f64 / 48000.;
        let env = (x.min(length - x) / 0.03).clamp(0., 1.);
        frame[channel] = amp * (env * (std::f64::consts::TAU * HZ[channel] * x).sin()) as f32;
    }
}
fn tones(s: &Shared, enc: &Encoder) -> AudioResult<()> {
    let start = Instant::now();
    let mut meter = ChannelMeter::default();
    let mut pcm = [0.; 480 * 6];
    let mut frames = 0;
    lock(&s.stats).cap_info = "逐声道测试 · 每路三秒".into();
    while !s.stopping() {
        let ch = (frames / 144000) % 6;
        let (gain, _, _, fps) = s.params();
        enc.set_fps(fps);
        tone(&mut pcm, ch, frames % 144000, 2., 0.0630957 * gain);
        let level = meter.process(&pcm)?;
        enc.submit(&pcm)?;
        frames += 480;
        {
            let mut t = lock(&s.stats);
            t.channel = ch;
            t.captured = frames as u64;
            t.last_capture = Some(Instant::now());
            t.enc = enc.stats();
            if let Some(m) = level {
                t.meter = m
            }
        }
        if let Some(e) = enc.error() {
            return Err(e.into());
        }
        while !s.stopping() && ms(start) < (frames / 48) as u64 {
            pause(1)
        }
    }
    Ok(())
}

pub fn exit_stalled(root: &std::path::Path) -> ! {
    let _ = config::write(
        &root.join("logs/last-error.txt"),
        "音频驱动长时间未释放。已停止重连并结束当前助手进程，请检查默认输出。",
    );
    std::process::exit(2)
}

#[cfg(test)]
mod tests;
