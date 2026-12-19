use std::collections::VecDeque;

#[derive(Default)]
pub struct Budget(VecDeque<u64>);
impl Budget {
    fn count(&mut self, ms: u64) -> usize {
        self.0.retain(|t| ms.saturating_sub(*t) < 120000);
        self.0.len()
    }
    pub fn delay(&mut self, ms: u64) -> u64 {
        [1000, 2500, 6000, 12000][self.count(ms)]
    }
    pub fn spend(&mut self, ms: u64) -> bool {
        if self.count(ms) >= 3 {
            return false;
        }
        self.0.push_back(ms);
        true
    }
}
#[derive(Default)]
pub struct Reserve {
    until: u64,
    pub activations: u64,
}
impl Reserve {
    // This changes where already-encoded audio waits, not the capture clock's
    // 96/160 ms target. Always leave room for one complete IEC 61937 burst.
    const NORMAL: u32 = 20 * 48;
    const GUARDED: u32 = 40 * 48;
    const WARNING_MS: u64 = 1_500;
    const RECOVERY_MS: u64 = 12_000;

    pub fn threshold(
        &mut self,
        ms: u64,
        gap: u64,
        pad: u32,
        capacity: u32,
        fps: bool,
        playing: bool,
    ) -> u32 {
        let room = capacity.saturating_sub(1536);
        if !fps || !playing || room <= Self::NORMAL {
            self.until = 0;
            return if fps { Self::NORMAL.min(room) } else { room };
        }
        // A normal poll takes about 2 ms. A slower wake or a buffer near the
        // 10 ms silence cutoff can precede a longer stall. Move ready bursts
        // to the device early, never pad the queue with extra silence here.
        let hold = if gap >= 14 || pad <= 8 * 48 {
            Self::RECOVERY_MS
        } else if gap >= 8 || pad <= 12 * 48 {
            Self::WARNING_MS
        } else {
            0
        };
        if hold != 0 {
            if ms >= self.until {
                self.activations = self.activations.saturating_add(1);
            }
            // A mild warning must not shorten an existing recovery period.
            self.until = self.until.max(ms.saturating_add(hold));
        }
        room.min(if ms < self.until {
            Self::GUARDED
        } else {
            Self::NORMAL
        })
    }
}
#[derive(Default, Clone, Copy)]
pub struct Progress {
    pub ms: u64,
    pub counts: [u64; 6],
}
#[derive(Default)]
pub struct Watch {
    prev: Option<Progress>,
    window: Progress,
    since: [u64; 3],
    bad: u8,
}
impl Watch {
    pub fn observe(&mut self, s: Progress) -> Option<&'static str> {
        let p = self.prev.replace(s);
        let Some(p) = p.filter(|p| {
            s.ms >= p.ms && s.ms - p.ms <= 3000 && (0..6).all(|i| s.counts[i] >= p.counts[i])
        }) else {
            self.window = s;
            self.since = [s.ms; 3];
            self.bad = 0;
            return None;
        };
        for i in 0..3 {
            if s.counts[i] != p.counts[i] {
                self.since[i] = s.ms
            }
        }
        let [capture, encode, output] = self.since.map(|t| s.ms - t);
        if output >= 2400 {
            return Some("数字输出停滞");
        }
        if capture >= 3400 {
            return Some("虚拟入口时钟停滞");
        }
        if encode >= 2400 && capture < 800 && s.counts[0] > 0 {
            return Some("AC3 编码停滞");
        }
        if s.ms - self.window.ms >= 6000 {
            let [pcm, enc, written, drops, empty, lost]: [u64; 6] =
                std::array::from_fn(|i| s.counts[i] - self.window.counts[i]);
            let impaired = (enc >= 90 && drops >= 10 && drops * 100 >= enc * 8)
                || (written >= 90 && empty >= 12 && empty * 100 >= written * 12)
                || (pcm >= 144000 && lost * 100 >= pcm * 12);
            self.bad = if impaired {
                self.bad.saturating_add(1)
            } else {
                0
            };
            self.window = s;
            if self.bad >= 2 {
                return Some("连续两个观察窗口大量丢包或欠载");
            }
        }
        None
    }
}
pub fn transient(code: i32) -> bool {
    matches!(
        code as u32,
        0x88890004
            | 0x88890026
            | 0x88890010
            | 0x8889000A
            | 0x80070490
            | 0x8007048F
            | 0x80010108
            | 0x800706BA
            | 0x80004005
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jitter_decays() {
        let mut r = Reserve::default();
        for (t, g, p, want) in [
            (0, 2, 970, 960),
            (20, 14, 900, 1920),
            (12019, 2, 970, 1920),
            (12020, 2, 970, 960),
            (14000, 2, 384, 1920),
        ] {
            assert_eq!(r.threshold(t, g, p, 3840, true, true), want)
        }
        assert_eq!(r.activations, 2);
        assert_eq!(r.threshold(15000, 2, 240, 1920, true, true), 384)
    }
    #[test]
    fn warning_expires_and_cannot_shorten_recovery() {
        let mut r = Reserve::default();
        for (ms, gap, pad, expected) in [
            (100, 7, 577, 960),
            (108, 8, 900, 1920),
            (1607, 2, 900, 1920),
            (1608, 2, 900, 960),
            (1610, 2, 576, 1920),
            (1624, 14, 900, 1920),
            (1634, 10, 900, 1920),
            (13623, 2, 900, 1920),
            (13624, 2, 900, 960),
        ] {
            assert_eq!(r.threshold(ms, gap, pad, 3840, true, true), expected);
        }
        assert_eq!(r.activations, 2);
    }

    #[test]
    fn startup_mode_switch_and_small_buffers_reset_protection() {
        let mut r = Reserve::default();
        assert_eq!(r.threshold(37, 37, 0, 3840, true, false), 960);
        assert_eq!(r.threshold(74, 37, 0, 1920, true, true), 384);
        assert_eq!(r.activations, 0);
        assert_eq!(r.threshold(84, 10, 900, 3000, true, true), 1464);
        assert_eq!(r.threshold(86, 2, 900, 3840, false, true), 2304);
        assert_eq!(r.threshold(88, 2, 900, 3840, true, true), 960);
        assert_eq!(r.threshold(90, 2, 0, 1536, true, true), 0);
        assert_eq!(r.threshold(92, 2, 0, 1535, true, true), 0);
    }

    // Deterministic render-only comparison. Sweep every whole-ms phase of
    // a 32 ms burst with a steady producer, then inject one long wake gap.
    // This isolates scheduling jitter, not FFmpeg stalls or USB disconnects.
    fn empty_phases(warning_ms: u64, stall_ms: u64, legacy: bool) -> usize {
        let mut empties = 0;
        for phase in 0..32 {
            let mut reserve = Reserve::default();
            let mut legacy_until = 0;
            let mut now = 0;
            let mut pad = (21 + phase) * 48;
            let mut software = 4608 - pad;
            for gap in [2; 40]
                .into_iter()
                .chain([warning_ms])
                .chain([2; 32])
                .chain([stall_ms])
            {
                now += gap;
                let frames = (gap * 48) as u32;
                if pad <= frames {
                    empties += 1;
                    break;
                }
                pad -= frames;
                software += frames;
                let threshold = if legacy {
                    if gap >= 14 || pad <= 384 {
                        legacy_until = now + 12000;
                    }
                    if now < legacy_until {
                        1920
                    } else {
                        960
                    }
                } else {
                    reserve.threshold(now, gap, pad, 3840, true, true)
                };
                if pad <= threshold && software >= 1536 {
                    software -= 1536;
                    pad += 1536;
                }
                assert!(pad <= 3840);
                assert_eq!(pad + software, 4608);
            }
        }
        empties
    }

    #[test]
    fn earlier_refill_covers_warned_jitter_at_the_same_total_depth() {
        for (stall, old_empty) in [(35, 15), (37, 17)] {
            assert_eq!(empty_phases(10, stall, true), old_empty);
            assert_eq!(empty_phases(10, stall, false), 0);
            // No preceding warning: the first stall cannot be predicted.
            assert_eq!(empty_phases(2, stall, false), old_empty);
        }
        // Even with advance warning the protection is deliberately bounded.
        assert!(empty_phases(10, 44, false) > 0);
        assert_eq!(empty_phases(2, 2, false), 0);
    }
    #[test]
    fn bounded_retries() {
        let mut r = Budget::default();
        for t in [0, 2500, 8500] {
            assert!(r.spend(t))
        }
        assert!(!r.spend(119999));
        assert!(r.spend(120000));
    }
    #[test]
    fn failures() {
        assert!(transient(0x80004005u32 as i32));
        assert!(transient(0x88890004u32 as i32));
        assert!(!transient(0x80070057u32 as i32));
    }
    #[test]
    fn sleep_and_stall() {
        let mut w = Watch::default();
        for ms in [0, 1600, 80000, 82000, 82400] {
            assert_eq!(
                w.observe(Progress { ms, counts: [0; 6] }).is_some(),
                ms == 82400
            )
        }
    }
    #[test]
    fn loss_needs_two_windows() {
        let mut w = Watch::default();
        for k in 0..=30 {
            assert_eq!(
                w.observe(Progress {
                    ms: k * 400,
                    counts: [k * 19200, k * 12, k * 12, k * 2, 0, 0]
                })
                .is_some(),
                k == 30
            )
        }
    }
}
