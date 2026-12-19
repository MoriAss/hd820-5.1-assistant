//! Offline transport tests, no device access. Set HD820_FFMPEG and run
//! cargo test --release -- --include-ignored

use hd820_audio::{validate_burst, Encoder, BURST_BYTES, CHANNELS, FRAMES_PER_BURST, SAMPLE_RATE};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

fn ffmpeg() -> PathBuf {
    std::env::var_os("HD820_FFMPEG")
        .expect("set HD820_FFMPEG")
        .into()
}

fn reference(pcm: &[f32]) -> Vec<u8> {
    // Use a separate, unbuffered reference encode. Some newer codecs flush
    // an additional delayed burst at EOF. Compare the actual bytes including
    // the tail, rather than assuming a fixed FFmpeg version.
    let mut command = Command::new(ffmpeg());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .args([
            "-loglevel",
            "error",
            "-f",
            "f32le",
            "-ar",
            "48000",
            "-ac",
            "6",
            "-channel_layout",
            "5.1",
            "-i",
            "pipe:0",
            "-c:a",
            "ac3",
            "-b:a",
            "640k",
            "-f",
            "spdif",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let bytes: Vec<_> = pcm.iter().copied().flat_map(f32::to_le_bytes).collect();
    let writer = thread::spawn(move || stdin.write_all(&bytes).unwrap());
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(output.status.success());
    output.stdout
}

#[test]
#[ignore = "set HD820_FFMPEG to an FFmpeg executable"]
fn fragmented_input_matches_independent_ffmpeg_byte_for_byte() {
    let tones = [125., 250., 375., 62.5, 500., 625.];
    let mut pcm = Vec::new();
    for frame in 0..FRAMES_PER_BURST * 3 {
        for hz in tones {
            pcm.push(
                (0.05 * (std::f64::consts::TAU * frame as f64 * hz / SAMPLE_RATE as f64).sin())
                    as f32,
            );
        }
    }
    let expected = reference(&pcm);
    assert!([3 * BURST_BYTES, 4 * BURST_BYTES].contains(&expected.len()));
    for fps in [false, true] {
        let encoder = Encoder::start(&ffmpeg(), fps).unwrap();
        for packet in pcm.chunks(CHANNELS * 127) {
            encoder.submit(packet).unwrap();
        }
        encoder.finish_input();
        encoder.stop(Duration::from_secs(4)).unwrap();
        assert_eq!(encoder.error(), None);
        assert!(encoder.is_finished());
        assert!(encoder.submit(&[0.; 6]).is_err());
        let mut actual = Vec::new();
        let mut burst = [0; BURST_BYTES];
        while encoder.try_take(&mut burst) {
            validate_burst(&burst).unwrap();
            actual.extend_from_slice(&burst);
        }
        let stats = encoder.stats();
        assert_eq!(stats.accepted_frames, (FRAMES_PER_BURST * 3) as u64);
        assert_eq!(stats.accepted_frames, stats.written_frames);
        assert_eq!(
            stats.queued_frames + stats.pending_bursts + stats.in_flight_frames,
            0
        );
        assert_eq!(stats.dropped_bursts + stats.dropped_input_frames, 0);
        assert_eq!(actual.len(), expected.len());
        assert!(
            actual == expected,
            "carrier bytes differ from independent encode"
        );
        eprintln!(
            "fps={fps}, bursts={}, first={} ms",
            stats.encoded_bursts, stats.first_burst_ms
        );
        encoder.stop(Duration::from_millis(100)).unwrap();
    }
}

#[test]
#[ignore = "set HD820_FFMPEG to an FFmpeg executable"]
fn oversized_fps_writes_bound_latency_and_account_for_every_frame() {
    let encoder = Encoder::start(&ffmpeg(), false).unwrap();
    let packet = vec![0.; 4 * FRAMES_PER_BURST * CHANNELS];
    assert!(encoder.submit(&packet).is_err());
    encoder.set_fps(true);
    for _ in 0..40 {
        encoder.submit(&packet).unwrap();
    }
    encoder.stop(Duration::from_secs(4)).unwrap();
    assert_eq!(encoder.error(), None);
    let s = encoder.stats();
    assert_eq!(s.input_overflows, 1);
    assert_eq!(s.max_queued_frames, 4608);
    assert_eq!(s.in_flight_frames, 0);
    assert_eq!(s.accepted_frames, 40 * 4 * FRAMES_PER_BURST as u64);
    assert!(s.written_frames > 0 && s.dropped_input_frames > 0);
    assert_eq!(s.accepted_frames, s.written_frames + s.dropped_input_frames);
    assert_eq!(s.encoded_bursts, s.pending_bursts + s.dropped_bursts);
    assert!(s.pending_bursts <= 4);
}

/// FFmpeg 9's default 4096-frame PCM reads used to stall here until EOF.
/// A real-time encoder has to deliver two complete bursts within this
/// finite 80 ms input budget, independent of CPU scheduling or launch time.
#[test]
#[ignore = "set HD820_FFMPEG to an FFmpeg executable"]
fn two_bursts_before_eof_with_only_eighty_ms_of_pcm() {
    let enc = Encoder::start(&ffmpeg(), true).unwrap();
    enc.submit(&vec![0.; 3840 * CHANNELS]).unwrap();
    let start = std::time::Instant::now();
    while enc.stats().encoded_bursts < 2
        && start.elapsed() < Duration::from_secs(4)
        && enc.error().is_none()
    {
        thread::sleep(Duration::from_millis(2))
    }
    let got = enc.stats().encoded_bursts;
    enc.stop(Duration::from_secs(2)).unwrap();
    assert_eq!(enc.error(), None);
    assert_eq!(got, 2);
}

#[test]
#[ignore = "set HD820_FFMPEG to an FFmpeg executable"]
fn scheduled_guards_live_on_their_own_pipe_threads() {
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::time::Instant;

    // Deliberately !Send, like an OS thread-local scheduling guard.
    struct Guard(Rc<mpsc::Sender<(thread::ThreadId, bool)>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.send((thread::current().id(), false));
        }
    }
    let (tx, rx) = mpsc::channel();
    let enc = Encoder::start_scheduled(&ffmpeg(), true, move || {
        tx.send((thread::current().id(), true)).unwrap();
        Guard(Rc::new(tx.clone()))
    })
    .unwrap();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (id, entered) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(entered && !ids.contains(&id));
        ids.push(id);
    }
    let start = Instant::now();
    let mut burst = [0; BURST_BYTES];
    for i in 1..=95 {
        enc.submit(&[0.; 480 * CHANNELS]).unwrap();
        while enc.try_take(&mut burst) {
            validate_burst(&burst).unwrap();
        }
        thread::sleep(Duration::from_millis(i * 10).saturating_sub(start.elapsed()));
    }
    assert!(rx.try_recv().is_err());
    enc.finish_input();
    let before = enc.stats();
    enc.stop(Duration::from_secs(3)).unwrap();
    assert_eq!(enc.error(), None);
    let after = enc.stats();
    assert!(before.max_pipe_us > 0 && before.max_burst_gap_us > 0);
    assert_eq!(before.max_burst_gap_us, after.max_burst_gap_us);
    assert_eq!(before.max_pipe_us, after.max_pipe_us);
    assert_eq!(after.pipe_backlog_frames, 0);
    for (id, entered) in rx.try_iter() {
        assert!(!entered && ids.contains(&id));
        ids.retain(|&entry| entry != id);
    }
    assert!(ids.is_empty());
}
