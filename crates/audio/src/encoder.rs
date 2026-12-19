use crate::{check_pcm, BURST_BYTES, CHANNELS, FRAMES_PER_BURST, SAMPLE_RATE};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_FRAMES: usize = SAMPLE_RATE * 96 / 1000;
const MAX_BURSTS: usize = 8;
const STDERR_CAPACITY: usize = 32 * 1024;
const WARMUP: Duration = Duration::from_millis(500);
// One AC-3 frame spans 32 ms at 48 kHz.
const BURST_PERIOD: Duration = Duration::from_millis(32);
type Burst = [u8; BURST_BYTES];

#[cfg(test)]
mod tests;

/// Validate the carrier and AC-3 frame size before exposing a burst to WASAPI.
/// The IEC 61937 payload contains byte-swapped pairs of AC-3 bytes.
pub fn validate_burst(b: &[u8]) -> Result<(), String> {
    const KBPS: [usize; 19] = [
        32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
    ];
    if b.len() != BURST_BYTES || b[..4] != [0x72, 0xF8, 0x1F, 0x4E] || b[4] != 1 || b[5] & 0x80 != 0
    {
        return Err("IEC 61937 AC-3 载波头无效".into());
    }
    let bits = usize::from(u16::from_le_bytes([b[6], b[7]]));
    // The 48 kHz sample-rate code is zero, size codes must be 0..=37.
    if b[8..10] != [0x77, 0x0B] || b[13] > 37 || b[12] >> 3 > 8 {
        return Err("需要有效的 48 kHz AC-3 帧".into());
    }
    let bytes = KBPS[usize::from(b[13] >> 1)] * 4;
    if bits != bytes * 8 || b[8 + bytes..].iter().any(|&byte| byte != 0) {
        return Err("AC-3 帧长度或载波填充错误".into());
    }
    Ok(())
}

#[derive(Default, Clone, Copy, Debug)]
pub struct EncoderStats {
    /// Includes frames later discarded in FPS mode.
    pub accepted_frames: u64,
    pub written_frames: u64,
    pub encoded_bursts: u64,
    pub dropped_input_frames: u64,
    pub dropped_bursts: u64,
    pub input_overflows: u64,
    pub queued_frames: u64,
    pub max_queued_frames: u64,
    pub in_flight_frames: u64,
    pub pending_bursts: u64,
    pub first_burst_ms: u64,
    /// Successful stdin write_all durations. Excludes conversion and queue locks.
    pub last_pipe_us: u64,
    pub max_pipe_us: u64,
    /// Time between consecutive complete, valid AC-3 bursts from stdout.
    pub last_burst_gap_us: u64,
    pub max_burst_gap_us: u64,
    /// Writes taking one AC-3 frame period or longer.
    pub pipe_stalls: u64,
    /// Gaps of at least two periods with enough PCM pending for one period.
    pub burst_stalls: u64,
    /// Estimated frames written to FFmpeg but not yet returned as AC-3.
    /// Excludes pending input, in-flight writes and the encoded output queue.
    pub pipe_backlog_frames: u64,
}

// Two preallocated rings keep whole-packet boundaries without one heap
// allocation per packet. A one-frame packet is the smallest possible packet.
struct Input {
    samples: VecDeque<f32>,
    lengths: VecDeque<usize>,
    complete: bool,
    error: Option<String>,
    stats: EncoderStats,
    measure_from: Option<Instant>,
    previous_burst: Option<Instant>,
    next_burst_frames: u64,
    ready_since: Option<Instant>,
}

impl Input {
    fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(MAX_FRAMES * CHANNELS),
            lengths: VecDeque::with_capacity(MAX_FRAMES),
            complete: false,
            error: None,
            stats: EncoderStats::default(),
            measure_from: None,
            previous_burst: None,
            next_burst_frames: FRAMES_PER_BURST as u64,
            ready_since: None,
        }
    }

    // Both I/O workers timestamp outside the lock. Warm up from the first
    // valid burst, not process creation, and freeze timing during EOF drain.
    fn written(&mut self, frames: u64, began: Instant, ended: Instant) {
        self.stats.written_frames += frames;
        if self.complete {
            return;
        }
        if self.stats.written_frames >= self.next_burst_frames {
            self.ready_since.get_or_insert(ended);
        }
        if self.measure_from.is_some_and(|from| began >= from) {
            let took = ended.duration_since(began);
            self.stats.last_pipe_us = took.as_micros() as u64;
            self.stats.max_pipe_us = self.stats.max_pipe_us.max(self.stats.last_pipe_us);
            self.stats.pipe_stalls += u64::from(took >= BURST_PERIOD);
        }
    }

    fn received(&mut self, at: Instant) {
        if self.complete {
            return;
        }
        let from = *self.measure_from.get_or_insert(at + WARMUP);
        if let Some(prev) = self.previous_burst.replace(at).filter(|t| *t >= from) {
            let gap = at.duration_since(prev);
            self.stats.last_burst_gap_us = gap.as_micros() as u64;
            self.stats.max_burst_gap_us = self
                .stats
                .max_burst_gap_us
                .max(self.stats.last_burst_gap_us);
            // A capture pause can also produce a long output gap. Count a
            // stall only if a full frame's input was available early enough.
            if gap >= BURST_PERIOD * 2
                && self
                    .ready_since
                    .is_some_and(|ready| at.saturating_duration_since(ready) >= BURST_PERIOD)
            {
                self.stats.burst_stalls += 1;
            }
        }
        self.next_burst_frames += FRAMES_PER_BURST as u64;
        self.ready_since = (self.stats.written_frames >= self.next_burst_frames).then_some(at);
    }

    fn push(&mut self, pcm: &[f32], fps: bool) -> Result<(), String> {
        check_pcm(pcm)?;
        if self.complete {
            return Err("编码器已停止接收音频".into());
        }
        if pcm.is_empty() {
            return Ok(());
        }
        let capacity = MAX_FRAMES * CHANNELS;
        if !fps && pcm.len() > capacity - self.samples.len() {
            self.stats.input_overflows += 1;
            return Err("编码器输入积压超过 96 毫秒".into());
        }
        self.stats.accepted_frames += (pcm.len() / CHANNELS) as u64;
        let skip = pcm.len().saturating_sub(capacity);
        self.stats.dropped_input_frames += (skip / CHANNELS) as u64;
        let keep = &pcm[skip..];
        while keep.len() > capacity - self.samples.len() {
            let len = self.lengths.pop_front().expect("PCM packet length");
            self.samples.drain(..len);
            self.stats.dropped_input_frames += (len / CHANNELS) as u64;
        }
        self.samples.extend(keep.iter().copied());
        self.lengths.push_back(keep.len());
        self.stats.queued_frames = (self.samples.len() / CHANNELS) as u64;
        self.stats.max_queued_frames = self.stats.max_queued_frames.max(self.stats.queued_frames);
        Ok(())
    }

    fn take(&mut self, scratch: &mut Vec<f32>) -> bool {
        let Some(count) = self.lengths.pop_front() else {
            return false;
        };
        scratch.clear();
        scratch.extend(self.samples.drain(..count));
        self.stats.in_flight_frames = (count / CHANNELS) as u64;
        self.stats.queued_frames -= self.stats.in_flight_frames;
        true
    }
}

struct Output {
    queue: VecDeque<Burst>,
    encoded: u64,
    dropped: u64,
    first_ms: u64,
}

impl Output {
    fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(MAX_BURSTS),
            encoded: 0,
            dropped: 0,
            first_ms: 0,
        }
    }

    fn push(&mut self, burst: &Burst, fps: bool, start: Instant) {
        if self.encoded == 0 {
            self.first_ms = start.elapsed().as_millis() as u64;
        }
        self.encoded += 1;
        let limit = if fps { 4 } else { MAX_BURSTS };
        while self.queue.len() >= limit {
            self.queue.pop_front();
            self.dropped += 1;
        }
        self.queue.push_back(*burst);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

struct Shared {
    fps: AtomicBool,
    input: Mutex<Input>,
    ready: Condvar,
    output: Mutex<Output>,
    stderr: Mutex<VecDeque<u8>>,
}

impl Shared {
    fn fail(&self, message: String) {
        let mut input = lock(&self.input);
        input.error.get_or_insert(message);
        input.complete = true;
        input.samples.clear();
        input.lengths.clear();
        input.stats.queued_frames = 0;
        self.ready.notify_all();
    }

    fn write_input(&self, mut pipe: impl Write) -> Result<(), String> {
        let mut samples = Vec::with_capacity(MAX_FRAMES * CHANNELS);
        let mut bytes = vec![0; MAX_FRAMES * CHANNELS * 4];
        loop {
            {
                let mut input = lock(&self.input);
                while !input.take(&mut samples) {
                    if input.complete {
                        return Ok(());
                    }
                    input = self.ready.wait(input).unwrap_or_else(|e| e.into_inner());
                }
            }
            // No queue lock during conversion or blocking pipe writes.
            let block = &mut bytes[..samples.len() * 4];
            for (dst, sample) in block.as_chunks_mut::<4>().0.iter_mut().zip(&samples) {
                dst.copy_from_slice(&sample.to_le_bytes());
            }
            let began = Instant::now();
            let result = pipe.write_all(block);
            let ended = Instant::now();
            let mut input = lock(&self.input);
            input.stats.in_flight_frames = 0;
            result.map_err(|e| format!("写入 FFmpeg 失败：{e}"))?;
            input.written((samples.len() / CHANNELS) as u64, began, ended);
        }
    }

    fn read_bursts(&self, mut pipe: impl Read, start: Instant) -> Result<(), String> {
        let mut burst = [0; BURST_BYTES];
        loop {
            let mut used = 0;
            while used < BURST_BYTES {
                match pipe.read(&mut burst[used..]) {
                    Ok(0) if used > 0 => {
                        return Err(format!("AC-3 载波被截断，仅收到 {used} 字节"))
                    }
                    Ok(0) if lock(&self.input).complete => return Ok(()),
                    Ok(0) => return Err("FFmpeg 提前关闭了输出管道".into()),
                    Ok(count) => used += count,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(format!("读取 FFmpeg 失败：{e}")),
                }
            }
            let received = Instant::now();
            validate_burst(&burst)?;
            lock(&self.input).received(received);
            lock(&self.output).push(&burst, self.fps.load(Ordering::Relaxed), start);
        }
    }

    fn read_stderr(&self, mut pipe: impl Read) -> Result<(), String> {
        let mut block = [0u8; 1024];
        loop {
            match pipe.read(&mut block) {
                Ok(0) => return Ok(()),
                Ok(count) => {
                    let mut tail = lock(&self.stderr);
                    let discard = (tail.len() + count).saturating_sub(STDERR_CAPACITY);
                    tail.drain(..discard);
                    tail.extend(&block[..count]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("读取 FFmpeg 诊断失败：{e}")),
            }
        }
    }
}

struct Process {
    child: Child,
    workers: Vec<JoinHandle<()>>,
    exited: bool,
}

/// One FFmpeg child per stream. Queue operations never wait on a pipe, a
/// process, or queue capacity. Only short memory copies take queue locks.
pub struct Encoder {
    shared: Arc<Shared>,
    process: Mutex<Process>,
}

impl Encoder {
    pub fn start(ffmpeg: &Path, fps: bool) -> Result<Self, String> {
        Self::start_scheduled(ffmpeg, fps, || ())
    }

    /// Install a thread-local scheduling guard on each audio pipe worker.
    /// The guards never cross threads. Stderr uses normal scheduling.
    pub fn start_scheduled<G>(
        ffmpeg: &Path,
        fps: bool,
        schedule: impl Fn() -> G + Clone + Send + 'static,
    ) -> Result<Self, String> {
        let path = ffmpeg
            .canonicalize()
            .map_err(|e| format!("无法定位 FFmpeg：{e}"))?;
        let mut command = Command::new(path);
        command
            .args([
                "-hide_banner",
                "-xerror",
                "-loglevel",
                "warning",
                "-nostats",
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-f",
                "f32le",
                "-ar",
                // FFmpeg 9 batches raw PCM into ~4096-frame reads at a
                // declared 48 kHz. Use a smaller demuxer time base ONLY
                // to limit read granularity. The samples remain 48 kHz.
                "8000",
                "-ac",
                "6",
                "-channel_layout",
                "5.1",
                "-blocksize",
                "36864",
                "-i",
                "pipe:0",
                "-map",
                "0:a:0",
                // Restore the real clock by relabeling the PCM before
                // encoding. asetrate never interpolates, drops or repeats
                // samples. The independent 48 kHz reference test guards it.
                "-af",
                "asetrate=48000",
                "-c:a",
                "ac3",
                "-b:a",
                "640k",
                "-ar",
                "48000",
                "-ac",
                "6",
                "-flush_packets",
                "1",
                "-f",
                "spdif",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let start = Instant::now();
        let mut child = command
            .spawn()
            .map_err(|e| format!("无法启动 FFmpeg：{e}"))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        // Own the child before starting workers so a partially failed launch
        // follows the same bounded shutdown path as a running stream.
        let encoder = Self {
            shared: Arc::new(Shared {
                fps: AtomicBool::new(fps),
                input: Mutex::new(Input::new()),
                ready: Condvar::new(),
                output: Mutex::new(Output::new()),
                stderr: Mutex::new(VecDeque::with_capacity(STDERR_CAPACITY)),
            }),
            process: Mutex::new(Process {
                child,
                workers: Vec::with_capacity(3),
                exited: false,
            }),
        };
        encoder.spawn("AC3 stderr", move |s| s.read_stderr(stderr))?;
        let schedule_output = schedule.clone();
        encoder.spawn("AC3 output", move |s| {
            let _guard = schedule_output();
            s.read_bursts(stdout, start)
        })?;
        encoder.spawn("AC3 input", move |s| {
            let _guard = schedule();
            s.write_input(stdin)
        })?;
        Ok(encoder)
    }

    fn spawn(
        &self,
        name: &str,
        job: impl FnOnce(&Shared) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        let shared = Arc::clone(&self.shared);
        let worker = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                if let Err(e) = job(&shared) {
                    shared.fail(e);
                }
            })
            .map_err(|e| format!("无法启动 {name} 线程：{e}"))?;
        lock(&self.process).workers.push(worker);
        Ok(())
    }

    pub fn submit(&self, pcm: &[f32]) -> Result<(), String> {
        let result = lock(&self.shared.input).push(pcm, self.shared.fps.load(Ordering::Relaxed));
        // Preserve the cause if the pipe failed between capture polls.
        result.map_err(|rejected| self.error().unwrap_or(rejected))?;
        self.shared.ready.notify_one();
        Ok(())
    }

    pub fn try_take(&self, out: &mut Burst) -> bool {
        let mut output = lock(&self.shared.output);
        let Some(burst) = output.queue.pop_front() else {
            return false;
        };
        *out = burst;
        true
    }

    pub fn set_fps(&self, enabled: bool) {
        self.shared.fps.store(enabled, Ordering::Relaxed);
    }

    pub fn stats(&self) -> EncoderStats {
        let mut stats = lock(&self.shared.input).stats;
        let output = lock(&self.shared.output);
        stats.encoded_bursts = output.encoded;
        stats.pending_bursts = output.queue.len() as u64;
        stats.dropped_bursts = output.dropped;
        stats.first_burst_ms = output.first_ms;
        stats.pipe_backlog_frames = stats
            .written_frames
            .saturating_sub(output.encoded * FRAMES_PER_BURST as u64);
        stats
    }

    pub fn error(&self) -> Option<String> {
        let mut message = lock(&self.shared.input).error.clone()?;
        let mut tail = lock(&self.shared.stderr);
        if !tail.is_empty() {
            message.push(' ');
            message.push_str(String::from_utf8_lossy(tail.make_contiguous()).trim());
        }
        Some(message)
    }

    pub fn finish_input(&self) {
        lock(&self.shared.input).complete = true;
        self.shared.ready.notify_all();
    }

    /// Finished means both the child and all workers have exited. Final
    /// bursts remain available in the bounded queue after completion.
    pub fn is_finished(&self) -> bool {
        let mut process = lock(&self.process);
        if !process.exited {
            match process.child.try_wait() {
                Ok(Some(status)) => {
                    process.exited = true;
                    if !status.success() {
                        self.shared.fail(format!("FFmpeg 异常退出：{status}"));
                    }
                }
                Ok(None) => (),
                Err(e) => self.shared.fail(format!("无法读取 FFmpeg 状态：{e}")),
            }
        }
        for idx in (0..process.workers.len()).rev() {
            if process.workers[idx].is_finished()
                && process.workers.swap_remove(idx).join().is_err()
            {
                self.shared.fail("AC-3 工作线程异常退出".into());
            }
        }
        process.exited && process.workers.is_empty()
    }

    /// Drain first. Reserve the last quarter of the timeout for terminating
    /// an unresponsive child. A timeout retains handles so callers can retry.
    pub fn stop(&self, timeout: Duration) -> Result<(), String> {
        let start = Instant::now();
        self.finish_input();
        let mut forced = false;
        while !self.is_finished() {
            let elapsed = start.elapsed();
            if !forced && elapsed >= timeout - timeout / 4 {
                let mut process = lock(&self.process);
                if !process.exited {
                    process
                        .child
                        .kill()
                        .map_err(|e| format!("无法终止 FFmpeg：{e}"))?;
                }
                forced = true;
            }
            if elapsed >= timeout {
                return Err("等待 AC-3 编码器退出超时".into());
            }
            thread::sleep((timeout - elapsed).min(Duration::from_millis(2)));
        }
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.stop(Duration::from_millis(1000));
    }
}
