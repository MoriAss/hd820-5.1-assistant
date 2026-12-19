use super::*;

#[test]
fn steady_pipe_timing_excludes_startup_starvation_and_drain() {
    let mut input = Input::new();
    let start = Instant::now();
    let t = |ms| start + Duration::from_millis(ms);
    let n = FRAMES_PER_BURST as u64;
    input.written(n, t(0), t(150));
    input.received(t(200));
    input.written(n, t(670), t(710));
    input.received(t(720));
    assert_eq!(input.stats.max_pipe_us, 0);
    assert_eq!(input.stats.max_burst_gap_us, 0);
    // A long gap with late input is observable but is not an encoder stall.
    input.written(n, t(800), t(831));
    input.received(t(840));
    assert_eq!(input.stats.max_burst_gap_us, 120_000);
    assert_eq!(input.stats.burst_stalls + input.stats.pipe_stalls, 0);
    // One write supplies two frames. The second frame was already pending.
    input.written(n * 2, t(840), t(872));
    input.received(t(904));
    input.received(t(968));
    assert_eq!(input.stats.pipe_stalls, 1);
    assert_eq!(input.stats.burst_stalls, 2);
    input.written(n, t(969), t(970));
    input.received(t(1000));
    input.complete = true;
    input.written(n, t(1010), t(2000));
    input.received(t(2500));
    assert_eq!(input.stats.written_frames, n * 7);
    assert_eq!(input.stats.pipe_stalls, 1);
    assert_eq!(input.stats.burst_stalls, 2);
    assert_eq!(input.stats.last_pipe_us, 1000);
    assert_eq!(input.stats.max_pipe_us, 32_000);
    assert_eq!(input.stats.last_burst_gap_us, 32_000);
    assert_eq!(input.stats.max_burst_gap_us, 120_000);
}

#[test]
fn strict_overflow_never_modifies_already_queued_pcm() {
    let mut input = Input::new();
    let pcm = vec![0.25; MAX_FRAMES * CHANNELS];
    input.push(&pcm, false).unwrap();
    assert!(input.push(&[0.0; CHANNELS], false).is_err());
    assert!(input.push(&[0.0; CHANNELS - 1], true).is_err());
    assert_eq!(input.stats.input_overflows, 1);
    assert_eq!(input.stats.dropped_input_frames, 0);
    assert_eq!(input.stats.accepted_frames, MAX_FRAMES as u64);
    assert_eq!(input.samples, pcm);
}

#[test]
fn fps_discards_whole_oldest_packets_and_keeps_aligned_tail() {
    let mut input = Input::new();
    let capacities = (input.samples.capacity(), input.lengths.capacity());
    for (tag, frames) in [(1.0, 1500), (2.0, 1500), (3.0, 2000)] {
        input.push(&vec![tag; frames * CHANNELS], true).unwrap();
    }
    assert_eq!(input.stats.dropped_input_frames, 1500);
    assert_eq!(input.stats.queued_frames, 3500);
    assert_eq!(input.samples[0], 2.0);
    let source: Vec<_> = (0..(MAX_FRAMES + 79) * CHANNELS)
        .map(|i| i as f32)
        .collect();
    input.push(&source, true).unwrap();
    assert_eq!(input.stats.dropped_input_frames, 5079);
    assert_eq!(input.stats.max_queued_frames, MAX_FRAMES as u64);
    assert_eq!(input.lengths.len(), 1);
    let mut scratch = Vec::new();
    assert!(input.take(&mut scratch));
    assert_eq!(&scratch, &source[79 * CHANNELS..]);
    assert_eq!(input.stats.in_flight_frames, MAX_FRAMES as u64);
    assert_eq!(
        capacities,
        (input.samples.capacity(), input.lengths.capacity())
    );
}

#[test]
fn burst_queue_mode_change_retains_newest_complete_bursts() {
    let mut out = Output::new();
    let start = Instant::now();
    for n in 0..10 {
        out.push(&[n; BURST_BYTES], n == 9, start);
    }
    assert_eq!(out.dropped, 6);
    assert_eq!(out.queue.len(), 4);
    for n in 6..10 {
        assert_eq!(out.queue.pop_front(), Some([n; BURST_BYTES]));
    }
}

#[test]
fn carrier_rejects_wrong_rate_size_sync_type_and_padding() {
    let mut burst = [0u8; BURST_BYTES];
    burst[..10].copy_from_slice(&[0x72, 0xf8, 0x1f, 0x4e, 1, 0, 0, 0x50, 0x77, 0x0b]);
    burst[12] = 8 << 3;
    burst[13] = 36;
    validate_burst(&burst).unwrap();
    assert!(validate_burst(&burst[1..]).is_err());
    for (index, mask) in [
        (0, 1),
        (4, 1),
        (4, 128),
        (5, 128),
        (6, 1),
        (8, 1),
        (12, 8),
        (13, 64),
        (13, 2),
        (BURST_BYTES - 1, 1),
    ] {
        let mut damaged = burst;
        damaged[index] ^= mask;
        assert!(validate_burst(&damaged).is_err(), "index {index}");
    }
}

#[test]
fn premature_eof_truncation_and_unbounded_stderr() {
    let state = Shared {
        fps: AtomicBool::new(false),
        input: Mutex::new(Input::new()),
        ready: Condvar::new(),
        output: Mutex::new(Output::new()),
        stderr: Mutex::new(VecDeque::new()),
    };
    assert!(state.read_bursts(io::empty(), Instant::now()).is_err());
    lock(&state.input).complete = true;
    assert!(state.read_bursts(&[0u8; 100][..], Instant::now()).is_err());
    state.read_bursts(io::empty(), Instant::now()).unwrap();
    let mut noisy = vec![b'!'; 3 * STDERR_CAPACITY];
    noisy.push(b'?');
    state.read_stderr(noisy.as_slice()).unwrap();
    let tail = lock(&state.stderr);
    assert_eq!(tail.len(), STDERR_CAPACITY);
    assert_eq!(tail.back(), Some(&b'?'));
}

#[test]
#[ignore = "set HD820_FFMPEG to an FFmpeg executable"]
fn unexpected_process_exit_and_retry_after_worker_timeout() {
    let path = std::env::var_os("HD820_FFMPEG").unwrap();
    let encoder = Encoder::start(Path::new(&path), false).unwrap();
    lock(&encoder.process).child.kill().unwrap();
    encoder.stop(Duration::from_secs(3)).unwrap();
    let error = encoder
        .error()
        .expect("failed child should publish the cause");
    assert_eq!(encoder.submit(&[0.; CHANNELS]).unwrap_err(), error);
    assert!(encoder.is_finished());
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let _ = rx.recv_timeout(Duration::from_secs(3));
    });
    lock(&encoder.process).workers.push(worker);
    assert!(encoder.stop(Duration::from_millis(10)).is_err());
    assert_eq!(lock(&encoder.process).workers.len(), 1);
    tx.send(()).unwrap();
    encoder.stop(Duration::from_secs(2)).unwrap();
    assert!(encoder.is_finished());
}
