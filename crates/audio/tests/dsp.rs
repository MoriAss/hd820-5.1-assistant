use hd820_audio::{
    map_pcm, BassManager, ChannelMeter, ClockSync, MeterSnapshot, CHANNELS, SAMPLE_RATE,
};
use std::f64::consts::TAU;

#[test]
fn integer_pcm_sign_extension_and_output_bounds() {
    for bits in [16, 24, 32] {
        let mut input = Vec::new();
        for sample in [i32::MIN, 1 << 30, -(1 << 29), 0, 1 << 28, -(1 << 27)] {
            input.extend_from_slice(&sample.to_le_bytes()[4 - bits as usize / 8..]);
        }
        let mut out = [99.0; 7];
        for mask in [0x3f, 0x60f] {
            assert_eq!(
                map_pcm(&input, 6, mask, bits, false, 2.0, &mut out).unwrap(),
                6
            );
            assert_eq!(out, [-1., 1., -0.5, 0., 0.25, -0.125, 99.]);
        }
        assert!(map_pcm(&input[1..], 6, 0x3f, bits, false, 1., &mut out).is_err());
        assert!(map_pcm(&input, 6, 0x3f, bits, false, 1., &mut out[..5]).is_err());
    }
}

#[test]
fn surround_downmix_and_nonfinite_inputs() {
    let samples = [f32::NAN, f32::INFINITY, f32::MAX, -0., 0.5, -1.0, 1.0, 0.5];
    let input: Vec<u8> = samples.into_iter().flat_map(f32::to_le_bytes).collect();
    let mut out = [0.; 6];
    map_pcm(&input, 8, 0x63f, 32, true, 1.0, &mut out).unwrap();
    assert_eq!(out, [0., 0., 1., 0., 0.75, -0.25]);
    assert!(out[3].is_sign_negative());
    map_pcm(&input, 8, 0x63f, 32, true, f32::NAN, &mut out).unwrap();
    assert_eq!(out, [0.; 6]);
    for (channels, mask, bits) in [
        (7, 0x13f, 32),
        (8, 0xff, 32),
        (8, 0x63f, 24),
        (6, 0x63f, 32),
    ] {
        assert!(map_pcm(&input, channels, mask, bits, true, 1., &mut out).is_err());
    }
}

#[test]
fn meter_publishes_only_exact_50ms_windows() {
    let mut meter = ChannelMeter::default();
    assert!(!MeterSnapshot::default().is_fresh());
    let frames = [0.5, -1.0, f32::NAN, 0.0, 1e-8, f32::INFINITY].repeat(2400);
    assert!(meter.process(&frames[..6]).unwrap().is_none());
    assert!(meter.process(&frames[..5]).is_err());
    let s = meter.process(&frames).unwrap().unwrap();
    assert!(s.is_fresh());
    assert!((s.peak_dbfs[0] + 6.0206).abs() < 1e-4);
    assert_eq!(s.rms_dbfs, s.peak_dbfs);
    assert_eq!(s.rms_dbfs[1..], [0., -72., -72., -72., -72.]);
    let next = meter.process(&vec![0.; 2399 * 6]).unwrap().unwrap();
    assert_eq!(next.peak_dbfs[1], 0.);
    assert!((next.rms_dbfs[1] + 10.0 * 2400.0f32.log10()).abs() < 1e-4);
}

#[test]
fn bass_preserves_main_channels_and_meets_butterworth_response() {
    for hz in [20.0, 40.0, 80.0, 200.0, 1000.0] {
        let mut data = Vec::with_capacity(SAMPLE_RATE * CHANNELS * 2);
        for frame in 0..2 * SAMPLE_RATE {
            let x = (0.2 * (TAU * hz * frame as f64 / SAMPLE_RATE as f64).sin()) as f32;
            data.extend_from_slice(&[x, x, x, -0., x, x]);
        }
        let before = data.clone();
        let mut bass = BassManager::default();
        for packet in data.chunks_mut(127 * CHANNELS) {
            bass.apply(packet, true, 1.0).unwrap();
        }
        let mut power = 0.0;
        for (i, &sample) in data.iter().enumerate() {
            if i % CHANNELS != 3 {
                assert_eq!(sample.to_bits(), before[i].to_bits());
            } else if i >= SAMPLE_RATE * CHANNELS {
                power += f64::from(sample).powi(2);
            }
        }
        let gain = (power / SAMPLE_RATE as f64 * 2.0).sqrt() / 0.2;
        let expected = 1.0 / (1.0 + (hz / 80.0).powi(8)).sqrt();
        assert!((gain / expected - 1.0).abs() < 0.02, "{hz} Hz: {gain}");
    }
}

#[test]
fn bass_bypass_ramp_clipping_and_reenable() {
    let mut bass = BassManager::default();
    let mut warm = [0.2, 0.2, 0.2, -0.0, 0.2, 0.2].repeat(SAMPLE_RATE);
    bass.apply(&mut warm, false, 1.0).unwrap();
    assert!(warm[3].is_sign_negative());
    let mut ramp = warm.clone();
    bass.apply(&mut ramp, true, 0.5).unwrap();
    assert!(ramp[3].abs() < 0.00005);
    assert!((ramp[2399 * 6 + 3] - 0.1 * (1.0 - (-1.0f32).exp())).abs() < 1e-6);
    let mut high = [1.0; 6];
    bass.apply(&mut high, true, 1.0).unwrap();
    assert_eq!(high[3], 1.0);
    assert_eq!(bass.stats().clipped_samples, 1);
    let mut bad = [f32::NAN; 6];
    bass.apply(&mut bad, true, 1.0).unwrap();
    assert!(bad[3].is_finite());
    assert_eq!(bass.stats().invalid_samples, 6);
    bass.apply(&mut warm, false, 0.5).unwrap();
    assert_eq!(bass.stats().smoothed_level, 0.);
    let mut native = [0., 0., 0., -0., 0., 0.];
    bass.apply(&mut native, false, 1.).unwrap();
    assert!(native[3].is_sign_negative());
    assert!(bass.apply(&mut [0.; 7], true, 1.).is_err());
}

#[test]
fn clock_unity_slew_limits_and_controller_reset() {
    let mut sync = ClockSync::default();
    let input = [0.1, 0.2, 0.3, -0.0, f32::NAN, f32::INFINITY].repeat(480);
    let mut out = vec![0.; ClockSync::max_output_samples(input.len())];
    assert_eq!(sync.process(&input, &mut out).unwrap(), input.len());
    assert_eq!(out[..6], [0.1, 0.2, 0.3, -0.0, 0., 0.]);
    assert!(out[3].is_sign_negative());
    assert!(sync.process(&input[1..], &mut out).is_err());
    sync.update_buffer(f64::NAN, 4608., 0.01);
    assert_eq!(sync.target_ppm(), 0.);
    sync.update_buffer(30000., 4608., 0.01);
    assert_eq!(sync.target_ppm(), 5000.);
    assert!(sync.process(&input, &mut out[..6]).is_err());
    sync.process(&input, &mut out).unwrap();
    assert!((sync.correction_ppm() - 5.).abs() < 0.02);
    let old = (
        sync.input_frames(),
        sync.output_frames(),
        sync.correction_ppm(),
    );
    sync.reset_controller();
    assert_eq!(sync.target_ppm(), 0.);
    assert_eq!(
        old,
        (
            sync.input_frames(),
            sync.output_frames(),
            sync.correction_ppm()
        )
    );
}

#[test]
fn clock_boundary_continuity_and_channel_isolation() {
    for sign in [-1., 1.] {
        let mut sync = ClockSync::default();
        sync.update_buffer(4608. + 250. * sign, 4608., 0.01);
        let mut out = vec![0.; ClockSync::max_output_samples(2048 * CHANNELS)];
        let mut last = None;
        for frames in [1, 127, 480, 960, 1536, 37, 2048]
            .into_iter()
            .cycle()
            .take(240)
        {
            let mut data = Vec::with_capacity(frames * 6);
            for i in 0..frames {
                for ch in 0..6 {
                    data.push(
                        ((sync.input_frames() as usize + i) as f64 * 1e-6 + 0.1 * ch as f64) as f32,
                    );
                }
            }
            let n = sync.process(&data, &mut out).unwrap();
            for frame in out[..n].as_chunks::<6>().0 {
                if let Some(prev) = last {
                    assert!((0.88..1.13).contains(&((frame[0] - prev) * 1e6)));
                }
                last = Some(frame[0]);
                for (ch, sample) in frame.iter().enumerate() {
                    assert!((sample - frame[0] - ch as f32 * 0.1).abs() < 3e-7);
                }
            }
        }
        assert_eq!(sync.output_frames() < sync.input_frames(), sign > 0.);
    }
}

#[test]
#[ignore = "20 minute synthetic clock drift simulation, run in release mode"]
fn clock_tracks_drift_reversal_with_noisy_telemetry() {
    let mut sync = ClockSync::default();
    let mut out = vec![0.; ClockSync::max_output_samples(481 * 6)];
    let mut depth = 4608.;
    let mut carry = 0.;
    let mut sum = 0.;
    let block = [0.; 481 * 6];
    for i in 0..120000 {
        let time = i as f64 * 0.01;
        carry += if i < 60000 { 480.48 } else { 479.52 };
        let frames = carry as usize;
        carry -= frames as f64;
        let n = sync.process(&block[..frames * 6], &mut out).unwrap();
        depth += (n / 6) as f64 - 480.;
        sum += depth + 768. * (TAU * time / 0.032).sin() + 96. * (TAU * time / 0.17).sin();
        if i % 50 == 49 {
            sync.update_buffer(sum / 50., 4608., 0.5);
            sum = 0.;
        }
        assert!((1536.0..7680.0).contains(&depth));
        if time > 1140. {
            assert!((depth - 4608.).abs() < 16.);
        }
    }
    assert!((sync.correction_ppm() + 1000.).abs() < 100.);
}
