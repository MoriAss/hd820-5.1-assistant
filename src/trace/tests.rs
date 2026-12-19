use super::*;
use serde_json::Value;
use std::{env, path::PathBuf};
fn folder(name: &str) -> PathBuf {
    let p = env::temp_dir().join(format!(
        "hd820-test-{}-{}-{}",
        std::process::id(),
        config::now(),
        name
    ));
    fs::create_dir(&p).unwrap();
    p
}
fn remove(p: &Path) {
    for file in ["logs/incidents.jsonl", "logs/incidents.previous.jsonl"] {
        let f = p.join(file);
        if f.exists() {
            fs::remove_file(f).unwrap()
        }
    }
    fs::remove_dir(p.join("logs")).unwrap();
    fs::remove_dir(p).unwrap()
}

#[test]
fn startup_then_coalesced_snapshot_with_history_and_recovery() {
    let p = folder("snapshot");
    let (_, mut rec) = pair(Instant::now());
    let mut s = Sample::default();
    for ms in (0..=2000).step_by(10) {
        s.ms = ms;
        s.output_gap_ms = if ms == 100 { 30 } else { 2 };
        s.discontinuities = 1;
        s.audio_written = ms.saturating_sub(100) / 32;
        rec.observe(&p, s);
    }
    assert!(rec.active.is_none() && !p.join("logs").exists());
    for ms in (2010..=2600).step_by(10) {
        s.ms = ms;
        s.underruns = 1;
        s.pcm_dropped = 2400;
        s.pipe_stalls = u64::from(ms >= 2020);
        s.empty = u64::from(ms >= 2040);
        s.output_gap_ms = if ms == 2040 { 37 } else { 2 };
        rec.observe(&p, s);
    }
    assert_eq!((rec.summary.saved, rec.summary.failures), (1, 0));
    let text = fs::read_to_string(p.join("logs/incidents.jsonl")).unwrap();
    let w: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(w["first_ms"], 2010);
    assert_eq!(w["last_ms"], 2040);
    assert_eq!(w["unix_ms"], rec.epoch + 2010);
    assert_eq!(
        w["reasons"],
        serde_json::json!([
            "补静音",
            "PCM 丢帧",
            "管道写入慢",
            "输出耗尽",
            "输出调度间隔过长"
        ])
    );
    let rows = w["samples"].as_array().unwrap();
    assert_eq!(rows.first().unwrap()["ms"], 1010);
    assert_eq!(rows.last().unwrap()["ms"], 2540);
    assert!(!text.contains("MeterSnapshot") && !text.contains("endpoint"));
    remove(&p);
}
#[test]
fn channel_overload_only_discards_diagnostics() {
    let (src, mut rec) = pair(Instant::now());
    let mut s = Stats {
        real: 1,
        ..Stats::default()
    };
    for _ in 0..CAPACITY + 17 {
        src.publish(&mut s, EncoderStats::default(), true, 480, 2);
    }
    assert_eq!(s.trace_missed, 17);
    assert_eq!(s.underruns, 0);
    let p = folder("overload");
    rec.drain(&p);
    assert_eq!(rec.recent.len(), 192);
    src.publish(&mut s, EncoderStats::default(), true, 480, 2);
    rec.finish(&p, Some(5000));
    assert_eq!(rec.summary.saved, 1);
    assert!(rec.summary.latest.contains("诊断采样丢失、会话故障"));
    remove(&p)
}
#[test]
fn stop_flushes_partial_window_rotates_and_records_io_failure() {
    let p = folder("rotate");
    let dir = p.join("logs");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("incidents.jsonl");
    let old = dir.join("incidents.previous.jsonl");
    fs::write(&old, "old").unwrap();
    fs::File::create(&path).unwrap().set_len(LIMIT).unwrap();
    let (_, mut rec) = pair(Instant::now());
    let mut s = Sample {
        audio_written: 1,
        ..Sample::default()
    };
    rec.observe(&p, s);
    s.ms = 50;
    s.burst_stalls = 1;
    s.ac3_dropped = 1;
    rec.observe(&p, s);
    rec.finish(&p, None);
    assert_eq!(old.metadata().unwrap().len(), LIMIT);
    assert_eq!(rec.summary.saved, 1);
    assert!(rec.summary.latest.contains("AC3 丢包、编码出包慢"));
    rec.finish(&path, Some(55)); // A file cannot contain a log directory.
    assert_eq!(rec.summary.failures, 1);
    assert_eq!(rec.summary.saved, 1);
    remove(&p)
}
