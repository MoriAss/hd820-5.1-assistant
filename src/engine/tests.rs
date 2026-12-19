//! Production tone generator, FFmpeg and render loop with a simulated endpoint.
//! Only the Sink is replaced. No COM calls or changes to the default devices.

use super::*;
use std::cell::OnceCell;

const CAPACITY: u32 = 3840;
const BURST: u32 = dsp::FRAMES_PER_BURST as u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    SwitchModes,
    PaddingFailure,
    FrozenClock,
}

struct SimulatedSink {
    scenario: Scenario,
    started: Option<Instant>,
    filled_until: u64,
    prefill: u64,
    writes: u64,
    non_silent: u64,
    injected: OnceCell<Instant>,
}

impl SimulatedSink {
    fn frame(&self) -> u64 {
        let Some(start) = self.started else { return 0 };
        // Convert the total monotonic elapsed time to frames. Rounding
        // each polling interval individually would create clock drift.
        let now = self.injected.get().copied().unwrap_or_else(Instant::now);
        (now.duration_since(start).as_nanos() * 48_000 / 1_000_000_000) as u64
    }
}

impl Sink for &mut SimulatedSink {
    fn capacity(&self) -> u32 {
        CAPACITY
    }

    fn info(&self) -> String {
        "Simulated S/PDIF, 48000 Hz, 80 ms".into()
    }

    fn start(&mut self) -> wa::Result<()> {
        assert!(self.started.is_none());
        self.prefill = self.writes;
        self.started = Some(Instant::now());
        Ok(())
    }

    fn padding(&self) -> wa::Result<u32> {
        assert!(self.started.is_some());
        // Inject the failure only after actual tone bursts have reached
        // the endpoint. A frozen clock stops consuming any buffered PCM.
        if self.non_silent >= 6 && self.scenario != Scenario::SwitchModes {
            self.injected.get_or_init(Instant::now);
            if self.scenario == Scenario::PaddingFailure {
                return Err(wa::Error {
                    hr: 0x80004005u32 as i32,
                    action: "读取输出缓冲状态失败",
                });
            }
        }
        Ok(self.filled_until.saturating_sub(self.frame()) as u32)
    }

    fn write(&mut self, bytes: &[u8]) -> wa::Result<()> {
        dsp::validate_burst(bytes).unwrap();
        let now = self.frame();
        self.filled_until = self.filled_until.max(now) + u64::from(BURST);
        assert!(
            self.filled_until - now <= u64::from(CAPACITY),
            "endpoint overflow"
        );
        if self.started.is_none() {
            assert_eq!(bytes, SILENCE.as_slice());
        } else if bytes != SILENCE.as_slice() {
            self.non_silent += 1;
        }
        self.writes += 1;
        Ok(())
    }
}

fn run(scenario: Scenario) {
    let path = PathBuf::from(std::env::var_os("HD820_FFMPEG").expect("set HD820_FFMPEG"));
    let start = Instant::now();
    let (sender, mut recorder) = trace::pair(start);
    let shared = Arc::new(Shared {
        trace: Some(sender),
        ..Shared::default()
    });
    let mut settings = Settings {
        volume: 80,
        fps: scenario != Scenario::SwitchModes,
        ..Settings::default()
    };
    shared.update(&settings);
    let enc = live_encoder(&path, &shared).unwrap();
    let mut sink = SimulatedSink {
        scenario,
        started: None,
        filled_until: 0,
        prefill: 0,
        writes: 0,
        non_silent: 0,
        injected: OnceCell::new(),
    };
    let mut watch = stability::Watch::default();
    let mut entered_fps = None;
    let mut returned_to_standard = None;
    let mut switched = false;
    let logs = std::env::temp_dir().join(format!(
        "hd820-sim-{}-{scenario:?}-{}",
        std::process::id(),
        config::now()
    ));
    std::fs::create_dir(&logs).unwrap();
    let stop = thread::scope(|scope| {
        scope.spawn(|| shared.worker(|| output_to(&shared, &enc, &mut sink, None)));
        scope.spawn(|| shared.worker(|| tones(&shared, &enc)));
        // Always request cancellation before asserting, so even a broken
        // progress counter cannot leave scoped workers running indefinitely.
        while !shared.stopping() && ms(start) < 7000 {
            recorder.drain(&logs);
            let stats = lock(&shared.stats).clone();
            if let Some(issue) = watch.observe(stats.sample(ms(start))) {
                shared.fail(Fault::recover(issue));
                break;
            }
            if scenario == Scenario::SwitchModes {
                match (entered_fps, returned_to_standard) {
                    (None, _) if stats.real >= 7 && stats.threshold == CAPACITY - BURST => {
                        entered_fps = Some(stats.real);
                        settings.fps = true;
                        shared.update(&settings);
                    }
                    (Some(at), None)
                        if stats.real >= at + 7 && matches!(stats.threshold, 960 | 1920) =>
                    {
                        returned_to_standard = Some(stats.real);
                        settings.fps = false;
                        shared.update(&settings);
                    }
                    (_, Some(at))
                        if stats.real >= at + 7 && stats.threshold == CAPACITY - BURST =>
                    {
                        switched = true;
                        break;
                    }
                    _ => (),
                }
            }
            pause(10);
        }
        shared.stop.store(true, Release);
        Instant::now()
    });
    enc.stop(Duration::from_secs(3)).unwrap();
    let stats = lock(&shared.stats).clone();
    let encoded = enc.stats();
    let fault = lock(&shared.fault).clone();
    recorder.finish(&logs, fault.as_ref().map(|_| ms(start)));
    assert_eq!(stats.trace_missed + recorder.summary.failures, 0);
    assert!(stats.pipe_schedule.iter().all(|s| !s.is_empty()));
    let report = logs.join("logs/incidents.jsonl");
    if fault.is_some() {
        assert!(recorder.summary.latest.contains("会话故障"));
        let evidence = std::fs::read_to_string(&report).unwrap();
        if scenario == Scenario::FrozenClock {
            assert!(evidence.contains("AC3 丢包"));
        }
        for line in evidence.lines() {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(!row["samples"].as_array().unwrap().is_empty());
        }
    }
    if report.exists() {
        std::fs::remove_file(&report).unwrap();
        std::fs::remove_dir(logs.join("logs")).unwrap()
    }
    std::fs::remove_dir(logs).unwrap();
    eprintln!(
        "{scenario:?}: first={}ms real={} underruns={} drops={} stop={}ms fault={fault:?}",
        encoded.first_burst_ms,
        stats.real,
        stats.underruns,
        encoded.dropped_bursts,
        ms(stop)
    );
    assert!(enc.is_finished());
    assert_eq!(enc.error(), None);
    assert!(enc.submit(&[0.; 6]).is_err());
    assert_eq!(encoded.queued_frames + encoded.in_flight_frames, 0);
    assert_eq!(stats.captured, encoded.accepted_frames);
    assert_eq!(
        stats.captured,
        encoded.written_frames + encoded.dropped_input_frames
    );
    assert_eq!(
        encoded.encoded_bursts,
        stats.real + encoded.dropped_bursts + encoded.pending_bursts
    );
    assert!(encoded.first_burst_ms < 7000 && stats.real >= 6 && sink.non_silent >= 6);
    assert_eq!(sink.writes, stats.rendered + sink.prefill);
    assert_eq!(
        sink.prefill,
        if scenario == Scenario::SwitchModes {
            2
        } else {
            1
        }
    );
    assert_eq!(shared.clock.load(Acquire) >> 24, stats.real);
    assert!(stats.pad <= CAPACITY);
    match scenario {
        Scenario::SwitchModes => {
            assert!(fault.is_none(), "{fault:?}");
            assert!(switched && stats.real >= 21);
            assert_eq!(encoded.input_overflows, 0);
        }
        Scenario::PaddingFailure => {
            let fault = fault.expect("padding failure must stop both workers");
            assert!(sink.injected.get().is_some() && fault.retry);
            assert!(fault.reason.contains("0x80004005"));
        }
        Scenario::FrozenClock => {
            let fault = fault.expect("watchdog must catch a stalled output");
            assert!(fault.retry);
            assert_eq!(fault.reason, "数字输出停滞");
            assert!(stop.duration_since(*sink.injected.get().unwrap()) >= Duration::from_secs(2));
            assert!(encoded.dropped_bursts > 0 && encoded.pending_bursts <= 4);
        }
    }
}

#[test]
#[ignore = "real-time test with HD820_FFMPEG and a simulated endpoint"]
fn render_switches_fps_and_stops_cleanly() {
    run(Scenario::SwitchModes);
}

#[test]
#[ignore = "real-time test with HD820_FFMPEG and a simulated endpoint"]
fn live_padding_error_preserves_retryable_hresult() {
    run(Scenario::PaddingFailure);
}

#[test]
#[ignore = "real-time test with HD820_FFMPEG and a simulated endpoint"]
fn live_frozen_output_triggers_watchdog() {
    run(Scenario::FrozenClock);
}

/// Exercises the real virtual clock and encoder. Never open a physical render
/// client, persist audio, or call set_default in this test.
#[test]
#[ignore = "requires HD820_FFMPEG and a single Voicemeeter source"]
fn virtual_capture_to_simulated_sink() {
    let before = crate::route::Fence::read(&crate::route::System).unwrap();
    let list = wa::endpoints().unwrap();
    let settings = Settings::default();
    let source = settings.input(&list).expect("one active source");
    let ff = PathBuf::from(std::env::var_os("HD820_FFMPEG").unwrap());
    let start = Instant::now();
    let (sender, mut recorder) = trace::pair(start);
    let shared = Arc::new(Shared {
        trace: Some(sender),
        ..Shared::default()
    });
    shared.update(&settings);
    let enc = live_encoder(&ff, &shared).unwrap();
    let mut sink = SimulatedSink {
        scenario: Scenario::SwitchModes,
        started: None,
        filled_until: 0,
        prefill: 0,
        writes: 0,
        non_silent: 0,
        injected: OnceCell::new(),
    };
    let logs = std::env::temp_dir().join(format!(
        "hd820-virtual-{}-{}",
        std::process::id(),
        config::now()
    ));
    std::fs::create_dir(&logs).unwrap();
    let secs = std::env::var("HD820_LAB_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(6)
        .clamp(3, 600);
    thread::scope(|scope| {
        scope.spawn(|| shared.worker(|| output_to(&shared, &enc, &mut sink, None)));
        scope.spawn(|| shared.worker(|| capture(&shared, &enc, &source.id)));
        let mut watchdog = stability::Watch::default();
        while !shared.stopping() && ms(start) < secs * 1000 {
            recorder.drain(&logs);
            let stats = lock(&shared.stats).clone();
            if let Some(issue) = watchdog.observe(stats.sample(ms(start))) {
                shared.fail(Fault::recover(issue));
                break;
            }
            pause(100);
        }
        shared.stop.store(true, Release);
    });
    enc.stop(Duration::from_secs(3)).unwrap();
    recorder.finish(&logs, None);
    let mut stats = lock(&shared.stats).clone();
    stats.incidents = recorder.summary;
    assert_eq!(stats.incidents.failures + stats.trace_missed, 0);
    assert!(stats.enc.max_pipe_us > 0 && stats.enc.max_burst_gap_us > 0);
    if logs.join("logs/incidents.jsonl").exists() {
        std::fs::remove_file(logs.join("logs/incidents.jsonl")).unwrap();
        let prior = logs.join("logs/incidents.previous.jsonl");
        if prior.exists() {
            std::fs::remove_file(prior).unwrap()
        }
        std::fs::remove_dir(logs.join("logs")).unwrap();
    }
    std::fs::remove_dir(logs).unwrap();
    eprintln!("{}", stats.json(ms(start), "VirtualToSimulation", None));
    let fault = lock(&shared.fault).clone();
    assert!(fault.is_none(), "{fault:?}");
    assert!(stats.captured > secs * 44000 && stats.real > secs * 25);
    assert_eq!(stats.enc.dropped_input_frames, 0);
    assert_eq!(stats.enc.dropped_bursts, 0);
    before.check(&crate::route::System).unwrap();
}
