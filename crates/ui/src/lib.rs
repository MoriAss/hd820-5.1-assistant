//! Native desktop controls for HD820. All audio, route and persistence policy
//! stays in the controller. No controller code runs on a Win32 callback stack.
mod native;
pub use native::run;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Starting,
    Running,
    Waiting,
    Testing,
    Stopping,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Meter {
    pub rms_db: f32,
    pub peak_db: f32,
}

const FLOOR: f32 = -72.0;

impl Default for Meter {
    fn default() -> Self {
        Self {
            rms_db: FLOOR,
            peak_db: FLOOR,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    pub sources: Vec<Device>,
    pub outputs: Vec<Device>,
    pub source_id: String,
    pub output_id: String,
    pub pending_port: Option<Device>,
    pub phase: Phase,
    pub status: String,
    pub detail: String,
    pub volume: u8,
    pub bass: u8,
    pub bass_enabled: bool,
    pub fps: bool,
    pub autostart: bool,
    /// FL, FR, C, LFE, SL, SR in dBFS. Return Meter::default() for stale data.
    pub meters: [Meter; 6],
    pub log: String,
    /// These last three fields are one-shot requests, consumed by snapshot().
    pub report: Option<String>,
    pub show: bool,
    /// Set only after resources have been released and routes restored.
    pub exit: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Tick,
    DevicesChanged,
    Visibility(bool),
    Refresh,
    SelectSource(String),
    SelectOutput(String),
    Start,
    Stop,
    ConfirmPort(String),
    Test,
    Restore,
    Diagnose,
    Autostart(bool),
    Volume(u8),
    BassEnabled(bool),
    Bass(u8),
    Fps(bool),
    Quit,
}

pub trait Controller {
    fn on_event(&mut self, event: Event);
    fn snapshot(&mut self) -> View;
}

impl Phase {
    fn active(self) -> bool {
        matches!(self, Self::Running | Self::Testing)
    }
    fn busy(self) -> bool {
        matches!(self, Self::Starting | Self::Stopping)
    }
    fn caption(self) -> &'static str {
        match self {
            Self::Idle => "已停止",
            Self::Starting => "正在连接",
            Self::Running => "运行中",
            Self::Waiting => "等待设备",
            Self::Testing => "声道测试",
            Self::Stopping => "正在释放",
            Self::Error => "连接异常",
        }
    }
}

impl View {
    fn editable(&self) -> bool {
        !self.phase.active() && !self.phase.busy()
    }
    fn can_start(&self, test: bool) -> bool {
        self.editable()
            && self.sources.iter().any(|s| s.id == self.source_id)
            && if self.pending_port.is_some() {
                !test
            } else {
                self.outputs.iter().any(|o| o.id == self.output_id)
            }
    }
    fn can_stop(&self) -> bool {
        self.phase.active() || matches!(self.phase, Phase::Waiting | Phase::Starting)
    }
    fn start_label(&self) -> &'static str {
        if self.pending_port.is_some() {
            "确认新端口"
        } else {
            "启动游戏 5.1"
        }
    }
    fn stop_label(&self) -> &'static str {
        match self.phase {
            Phase::Starting => "取消连接",
            Phase::Waiting => "取消等待",
            _ => "停止并恢复输出",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Levels {
    current: Meter,
    hold: f32,
    remaining: f32,
}

impl Default for Levels {
    fn default() -> Self {
        Self {
            current: Meter::default(),
            hold: FLOOR,
            remaining: 0.0,
        }
    }
}

impl Levels {
    fn update(&mut self, input: Meter, elapsed: f32) {
        if !input.peak_db.is_finite() || !input.rms_db.is_finite() || input.peak_db <= FLOOR + 0.1 {
            *self = Self::default();
            return;
        }
        let peak = input.peak_db.min(0.);
        let rms = input.rms_db.clamp(FLOOR, peak);
        self.current.rms_db = rms.max(self.current.rms_db - 30. * elapsed);
        self.current.peak_db = peak.max(self.current.peak_db - 48. * elapsed);
        if peak >= self.hold {
            self.hold = peak;
            self.remaining = 1.2;
        } else {
            let decay = (elapsed - self.remaining).max(0.);
            self.remaining = (self.remaining - elapsed).max(0.);
            self.hold = peak.max(self.hold - 18. * decay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn device(id: &str) -> Device {
        Device {
            id: id.to_string(),
            label: id.to_string(),
        }
    }

    #[test]
    fn no_stale_or_unconfirmed_target_for_test() {
        let mut v = View {
            sources: vec![device("source")],
            outputs: vec![device("new")],
            source_id: "source".into(),
            output_id: "old".into(),
            phase: Phase::Waiting,
            ..View::default()
        };
        assert!(!v.can_start(false) && !v.can_start(true) && v.can_stop());
        v.pending_port = Some(device("new"));
        assert!(v.can_start(false) && !v.can_start(true));
        v.pending_port = None;
        v.output_id = "new".into();
        assert!(v.can_start(true));
        v.phase = Phase::Starting;
        assert!(!v.can_start(false) && v.can_stop());
        v.phase = Phase::Stopping;
        assert!(!v.can_start(false) && !v.can_stop());
    }

    #[test]
    fn meter_holds_then_decays_and_clears_on_silence() {
        let mut l = Levels::default();
        l.update(
            Meter {
                rms_db: -12.,
                peak_db: -6.,
            },
            0.05,
        );
        let quiet = Meter {
            rms_db: -48.,
            peak_db: -36.,
        };
        l.update(quiet, 1.);
        assert_eq!(l.current.rms_db, -42.);
        assert_eq!(l.hold, -6.);
        l.update(quiet, 0.4);
        assert!((l.hold + 9.6).abs() < 0.001);
        l.update(Meter::default(), 0.1);
        assert_eq!(l, Levels::default());
        l.update(
            Meter {
                rms_db: f32::NAN,
                peak_db: -2.,
            },
            0.1,
        );
        assert_eq!(l, Levels::default());
    }
}
