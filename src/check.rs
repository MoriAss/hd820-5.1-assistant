use crate::{
    config::{self, Settings},
    engine::{ms, pause, tone, SILENCE},
    Result,
};
use hd820_audio::{map_pcm, validate_burst, BassManager, ChannelMeter, ClockSync, Encoder};
use hd820_wasapi as wa;
use std::{
    fmt::Write,
    path::Path,
    time::{Duration, Instant},
};

/// Only generated audio enters this path. No WASAPI client or recording.
pub fn offline(ff: &Path, full: bool) -> Result<Vec<u8>> {
    validate_burst(SILENCE)?;
    let enc = Encoder::start(ff, false)?;
    let clock = Instant::now();
    let mut output = Vec::new();
    let mut scratch = [0; 6144];
    let mut input = [0.; 1536 * 6];
    let mut mapped = [0.; 1536 * 6];
    let mut bytes = [0; 1536 * 6 * 4];
    let mut resampled = vec![0.; ClockSync::max_output_samples(mapped.len())];
    let mut meter = ChannelMeter::default();
    let mut bass = BassManager::default();
    let mut sync = ClockSync::default();
    let mut count = 0usize;
    let total = if full { 192 } else { 3 };
    loop {
        while enc.try_take(&mut scratch) {
            validate_burst(&scratch)?;
            if output.len() >= 6144 * (total + 1) {
                return Err("编码包数量过多".into());
            }
            output.extend_from_slice(&scratch)
        }
        if let Some(e) = enc.error() {
            return Err(e);
        }
        if ms(clock) > 12000 {
            return Err("离线编码检查超时".into());
        }
        // Offline synthesis can outrun the reader by many seconds. Bound
        // everything in flight, including packets buffered inside FFmpeg.
        // Leave two slots for EOF flush and the consumer's next wakeup.
        let outstanding = count.saturating_sub(output.len() / 6144);
        if count < total && outstanding < 6 && enc.stats().queued_frames <= 1536 {
            if full {
                tone(&mut input, count / 32, count % 32 * 1536, 0.8, 0.05)
            }
            for (chunk, v) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(input.iter()) {
                chunk.copy_from_slice(&v.to_le_bytes())
            }
            let n = map_pcm(&bytes, 6, 0x60f, 32, true, 1., &mut mapped)?;
            bass.apply(&mut mapped[..n], false, 0.)?;
            meter.process(&mapped[..n])?;
            let used = sync.process(&mapped[..n], &mut resampled)?;
            enc.submit(&resampled[..used])?;
            count += 1;
            if count == total {
                enc.finish_input()
            }
        } else if enc.is_finished() && enc.stats().pending_bursts == 0 {
            break;
        } else {
            pause(1)
        }
    }
    enc.stop(Duration::from_secs(1))?;
    if let Some(e) = enc.error() {
        return Err(e);
    }
    let stats = enc.stats();
    if count != total
        || !(total..=total + 1).contains(&(output.len() / 6144))
        || stats.dropped_input_frames + stats.dropped_bursts != 0
    {
        return Err(format!(
            "编码包不完整，收到 {} 包，期望 {total} 包",
            output.len() / 6144
        ));
    }
    Ok(output)
}
pub fn list() -> Result<String> {
    let mut text = String::new();
    for e in wa::endpoints().map_err(|e| e.to_string())? {
        let _ = writeln!(
            text,
            "{} | {} | {} | {} | {} | {:?} | 游戏={} 媒体={} | 可用入口={} 数字候选={}",
            e.id,
            e.name,
            e.interface,
            e.hardware_key,
            e.driver_section,
            e.mix,
            e.default_console,
            e.default_multimedia,
            e.is_source(),
            e.is_output()
        );
    }
    Ok(text)
}
pub fn diagnose(root: &Path, c: &Settings) -> (bool, String) {
    let mut text = format!(
        "HD820 · Rust {}　无声检查\r\n不播放声音，不切换默认设备。\r\n",
        env!("CARGO_PKG_VERSION")
    );
    let mut ok = true;
    match config::ffmpeg(root).and_then(|p| offline(&p, false).map(|_| p)) {
        Ok(ff) => {
            let _ = writeln!(text, "AC3 / IEC 61937 静音编码通过 · {}", ff.display());
        }
        Err(e) => {
            ok = false;
            let _ = writeln!(text, "编码器检查失败，{e}");
        }
    }
    match wa::endpoints() {
        Ok(all) => {
            if let Some(s) = c.input(&all) {
                let _ = writeln!(text, "虚拟入口 · {} · 48 kHz", s.name);
            } else {
                ok = false;
                text.push_str("请指定 48 kHz 多声道 Voicemeeter 入口。\n")
            }
            let choice = c.choose(&all);
            let _ = writeln!(text, "{}", choice.hint());
            if !matches!(choice, config::Choice::Ready(_)) {
                ok = false
            }
            for e in all.iter().filter(|e| e.is_output()) {
                let _ = writeln!(text, "  {} · {}", e.name, short(&e.id));
            }
        }
        Err(e) => {
            ok = false;
            let _ = writeln!(text, "设备枚举失败，{e}");
        }
    }
    match crate::platform::Handle::busy() {
        Ok(true) => text.push_str("音频锁已被助手占用，切换版本前请先退出正在运行的版本。\n"),
        Err(e) => {
            ok = false;
            let _ = writeln!(text, "无法读取运行状态，{e}");
        }
        _ => (),
    }
    if root.join(crate::route::JOURNAL).exists() {
        text.push_str("存在 Rust 版输出记录，停止后可点“恢复原输出”。\n")
    }
    if let Ok(raw) = config::read(&root.join("logs/live-state.json")) {
        if let Some(note) = health(&raw, config::now()) {
            text.push_str(&note);
        }
    }
    text.push_str("本次检查不验证独占输出、USB 热插拔及功放解码。");
    (ok, text)
}

// Treat this as the most recent observation, never a liveness check.
fn health(raw: &str, now: u64) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let n = |key: &str| v[key].as_u64();
    let state = match (v["Phase"].as_str()?, now.checked_sub(n("UpdatedUnixMs")?)) {
        ("Running", Some(0..=10000)) => "最近 10 秒内的运行记录",
        ("Testing", Some(0..=10000)) => "最近 10 秒内的测试记录",
        _ => "历史记录",
    };
    let mut note = format!(
        "{state} · 累计 {} 秒 · 补静音 {} · 耗尽 {} · 丢 AC3 {} 包 · 丢 PCM {} 帧\n管道慢写 {} · 出包延迟 {} · 异常记录 {} 组 · 写入失败 {} · 漏采样 {}\n",
        n("AudioUptimeMs")?/1000,n("Underruns")?,n("OutputEmptyEvents")?,n("DroppedBursts")?,n("DroppedInputFrames")?,
        n("EncoderPipeStalls")?,n("EncoderBurstStalls")?,n("IncidentWindows")?,n("IncidentWriteFailures")?,n("TraceMissedSamples")?);
    if let Some(latest) = v["LatestIncident"].as_str().filter(|s| !s.is_empty()) {
        let _ = writeln!(note, "最近一次 · {latest}");
    }
    Some(note)
}
pub fn short(id: &str) -> &str {
    let end = id.trim_end_matches('}');
    end.get(end.len().saturating_sub(8)..).unwrap_or(end)
}

#[test]
fn stale_or_invalid_report_does_not_claim_current_playback() {
    let mut s = crate::engine::Stats::default();
    s.enc.dropped_input_frames = 2400;
    s.incidents.latest = "测试记录".into();
    let raw = s.json(24000, "Running", None);
    let text = health(&raw, config::now()).unwrap();
    assert!(
        text.contains("丢 PCM 2400 帧") && text.contains("测试记录") && text.contains("运行记录")
    );
    for now in [0, config::now() + 11000] {
        assert!(health(&raw, now).unwrap().starts_with("历史记录"));
    }
    assert!(health("{}", 0).is_none());
}
