//! One supervisor owns the route journal, recovery state and session lifetime.
//! The GUI exchanges commands and snapshots only. No device I/O in callbacks.
use crate::{
    check,
    config::{self, Choice, Settings},
    engine::{self, lock, ms, Fault, Session},
    platform::{self, Handle},
    route::{self, Fence, System},
    stability::{Budget, Watch},
    Result,
};
use hd820_ui::{Controller, Device, Event, Meter, Phase, View};
use hd820_wasapi::{self as wa, Endpoint};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

struct Front {
    tx: Sender<Event>,
    view: Arc<Mutex<View>>,
    show: Handle,
    quit: Handle,
}
impl Controller for Front {
    fn on_event(&mut self, e: Event) {
        if !matches!(e, Event::Tick) {
            // A Win32 scroll/selection callback is followed by an immediate
            // snapshot. Keep it from painting the previous slider value.
            {
                let mut v = lock(&self.view);
                match &e {
                    Event::Volume(x) => v.volume = *x,
                    Event::Bass(x) => v.bass = *x,
                    Event::BassEnabled(x) => v.bass_enabled = *x,
                    Event::Fps(x) => v.fps = *x,
                    Event::SelectSource(x) => v.source_id.clone_from(x),
                    Event::SelectOutput(x) => {
                        v.output_id.clone_from(x);
                        v.pending_port = None
                    }
                    _ => {}
                }
            }
            let _ = self.tx.send(e);
        }
    }
    fn snapshot(&mut self) -> View {
        if self.quit.take() {
            let _ = self.tx.send(Event::Quit);
        }
        let mut v = lock(&self.view);
        let mut result = v.clone();
        result.show |= self.show.take();
        v.show = false;
        v.report = None;
        result
    }
}
fn device(e: &Endpoint) -> Device {
    Device {
        id: e.id.clone(),
        label: format!("{} · {} · {}", e.name, e.interface, check::short(&e.id)),
    }
}
fn scan() -> Result<Vec<Endpoint>> {
    wa::endpoints().map_err(|e| e.to_string())
}
fn stamp() -> String {
    let mut t = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond)
}
impl Drop for App {
    fn drop(&mut self) {
        if let Some(a) = &self.active {
            a.session.cancel();
            if a.switched {
                let _ = route::restore(&self.root);
            }
        }
    }
}
struct Active {
    session: Session,
    // Field order matters. Drop must join the session before unlocking v3.
    _gate: Handle,
    device: Endpoint,
    before: Fence,
    switched: bool,
    stop_at: Option<u64>,
    fault: Option<Fault>,
    watch: Watch,
    last_watch: u64,
    last_save: u64,
    reported: u64,
    warned: bool,
}
struct Waiting {
    before: Fence,
    since: u64,
    due: u64,
    earliest: u64,
    stable: Option<Endpoint>,
}
impl Waiting {
    fn stable_at(&mut self, now: u64, port: Option<&Endpoint>) -> bool {
        let Some(port) = port else {
            self.stable = None;
            return false;
        };
        if self
            .stable
            .as_ref()
            .is_some_and(|prior| config::same(prior, port))
        {
            return now >= self.due;
        }
        self.stable = Some(port.clone());
        self.due = now + 650;
        false
    }
}
struct App {
    root: PathBuf,
    c: Settings,
    v: View,
    all: Vec<Endpoint>,
    selected: Option<Endpoint>,
    log: VecDeque<String>,
    origin: Instant,
    active: Option<Active>,
    waiting: Option<Waiting>,
    budget: Budget,
    visible: bool,
    dirty: Option<u64>,
    quitting: bool,
    pending_scan: Option<u64>,
    report: Option<thread::JoinHandle<String>>,
    telemetry_error: bool,
}
impl App {
    fn new(root: PathBuf, c: Settings) -> Self {
        Self {
            root,
            c,
            v: View::default(),
            all: vec![],
            selected: None,
            log: VecDeque::new(),
            origin: Instant::now(),
            active: None,
            waiting: None,
            budget: Budget::default(),
            visible: true,
            dirty: None,
            quitting: false,
            pending_scan: None,
            report: None,
            telemetry_error: false,
        }
    }
    fn now(&self) -> u64 {
        ms(self.origin)
    }
    fn log(&mut self, text: impl AsRef<str>) {
        let line = format!(
            "{}  {}",
            stamp(),
            text.as_ref().chars().take(1000).collect::<String>()
        );
        if self.log.len() >= 80 {
            self.log.pop_front();
        }
        if !self.root.as_os_str().is_empty() {
            let _ = config::event(&self.root, &line);
        }
        self.log.push_back(line);
        self.v.log = self.log.iter().cloned().collect::<Vec<_>>().join("\r\n");
    }
    fn error(&mut self, e: impl Into<String>) {
        let e = e.into();
        self.waiting = None;
        self.v.phase = Phase::Error;
        self.v.status = "操作未完成".into();
        self.v.detail = e.clone();
        self.log(e)
    }
    fn idle(&mut self) {
        self.waiting = None;
        self.v.phase = Phase::Idle;
        self.v.status = "已停止".into();
        self.v.detail = "请核对虚拟入口和 HD820 数字输出".into();
    }
    fn flush(&mut self) {
        if self.dirty.take().is_some() {
            if let Err(e) = self.c.save(&self.root) {
                self.log(format!("未保存设置，{e}"))
            }
        }
    }
    fn changed(&mut self) {
        self.dirty = Some(self.now() + 400);
        if let Some(a) = &self.active {
            a.session.update(&self.c)
        }
    }
    fn present(&mut self, shared: &Mutex<View>) {
        self.v.fps = self.c.fps;
        self.v.volume = self.c.volume;
        self.v.bass_enabled = self.c.bass_enabled;
        self.v.bass = self.c.bass;
        let mut out = lock(shared);
        if self.v.report.is_none() {
            self.v.report = out.report.take()
        }
        out.clone_from(&self.v);
        self.v.report = None;
    }
    fn devices(&mut self, all: Vec<Endpoint>) {
        self.v.sources = all.iter().filter(|e| e.is_source()).map(device).collect();
        self.v.outputs = all.iter().filter(|e| e.is_output()).map(device).collect();
        self.v.source_id = self
            .c
            .input(&all)
            .map_or_else(|| self.c.source.clone(), |e| e.id.clone());
        self.v.pending_port = None;
        let choice = self.c.choose(&all);
        let hint = if let Some(e) = &self.selected {
            self.v.output_id = e.id.clone();
            if all.iter().any(|x| x.is_output() && config::same(e, x)) {
                "已手选数字输出，启动成功后记住"
            } else {
                "所选端口已变更，请重新选择"
            }
        } else {
            self.v.output_id = self.c.output.clone();
            match choice {
                Choice::Ready(e) => self.v.output_id = e.id.clone(),
                Choice::Confirm(e) => self.v.pending_port = Some(device(e)),
                _ => (),
            }
            choice.hint()
        };
        if self.v.phase == Phase::Idle || self.v.phase == Phase::Waiting {
            self.v.detail = if self.c.input(&all).is_none() {
                "请检查 48 kHz 多声道 Voicemeeter 入口".into()
            } else {
                hint.into()
            };
        }
        self.all = all;
    }
    fn refresh(&mut self) -> Result<()> {
        self.devices(scan()?);
        Ok(())
    }
    fn launch(
        &mut self,
        src: &Endpoint,
        out: &Endpoint,
        before: Fence,
        test: bool,
        automatic: bool,
    ) -> Result<()> {
        if self
            .root
            .join(route::JOURNAL)
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Err("上次输出尚未恢复，请先点“恢复原输出”".into());
        }
        let exe = config::ffmpeg(&self.root)?;
        let gate = Handle::audio()?;
        let fresh = match scan() {
            Err(_) if automatic => {
                self.wait(before);
                return Ok(());
            }
            other => other?,
        };
        if automatic
            && (!fresh.iter().any(|e| e.is_source() && config::same(src, e))
                || matches!(
                    self.c.choose(&fresh),
                    Choice::Missing | Choice::Confirm(_) | Choice::Ambiguous
                ))
        {
            self.wait(before);
            return Ok(());
        }
        if !fresh.iter().any(|e| e.is_source() && config::same(src, e))
            || !fresh.iter().any(|e| e.is_output() && config::same(out, e))
        {
            return Err("设备已变化，请刷新并重新确认".into());
        }
        if automatic && !matches!(self.c.choose(&fresh),Choice::Ready(e) if config::same(e,out)) {
            return Err("候选端口已变化，停止自动连接".into());
        }
        before.check(&System)?;
        let now = self.now();
        if automatic && !self.budget.spend(now) {
            return Err("两分钟内已尝试重连三次，请检查供电和 USB 连接后手动启动".into());
        }
        let mut live = self.c.clone();
        live.source = src.id.clone();
        live.remember(out)?;
        let session = Session::launch(&live, out.clone(), exe, test, None)?;
        self.active = Some(Active {
            session,
            _gate: gate,
            device: out.clone(),
            before,
            switched: false,
            stop_at: None,
            fault: None,
            watch: Watch::default(),
            last_watch: 0,
            last_save: 0,
            reported: 0,
            warned: false,
        });
        self.c.source = src.id.clone();
        self.waiting = None;
        self.v.pending_port = None;
        self.v.output_id = out.id.clone();
        self.v.phase = Phase::Starting;
        self.v.status = "正在连接".into();
        self.v.detail = format!("{} · 等待首个有效 AC3 包", out.name);
        self.log(format!(
            "{} · 端口 {}",
            if automatic {
                "自动连接"
            } else if test {
                "测试声道"
            } else {
                "手动连接"
            },
            check::short(&out.id)
        ));
        Ok(())
    }
    fn manual(&mut self, test: bool, confirm: Option<String>) -> Result<()> {
        if self.active.is_some() {
            return Ok(());
        }
        let src = self.c.input(&self.all).cloned().ok_or("请先选择虚拟入口")?;
        let out = if let Some(id) = confirm {
            match self.c.choose(&self.all) {
                Choice::Confirm(e) if e.id == id => e.clone(),
                _ => return Err("新端口状态已经改变，请重新核对".into()),
            }
        } else if let Some(e) = &self.selected {
            e.clone()
        } else {
            match self.c.choose(&self.all) {
                Choice::Ready(e) => e.clone(),
                x => return Err(x.hint().into()),
            }
        };
        let before = if let Some(w) = self.waiting.take() {
            w.before
        } else {
            Fence::read(&System)?
        };
        self.budget = Budget::default();
        self.launch(&src, &out, before, test, false)
    }
    fn wait(&mut self, before: Fence) {
        let now = self.now();
        self.selected = None;
        self.waiting = Some(Waiting {
            before,
            since: now,
            due: now + self.budget.delay(now),
            earliest: now + self.budget.delay(now),
            stable: None,
        });
        self.v.phase = Phase::Waiting;
        self.v.status = "等待设备重新连接".into();
        self.v.detail = "仅自动连接已确认的端口".into();
    }
    fn retry(&mut self) -> Result<()> {
        let now = self.now();
        let Some(mut w) = self.waiting.take() else {
            return Ok(());
        };
        if now < w.due {
            self.waiting = Some(w);
            return Ok(());
        }
        let interval = if now - w.since >= 30000 { 30000 } else { 1500 };
        let all = match scan() {
            Ok(v) => v,
            Err(e) => {
                self.v.detail = e;
                w.stable = None;
                w.due = now + interval;
                self.waiting = Some(w);
                return Ok(());
            }
        };
        self.devices(all);
        let choice = self.c.choose(&self.all);
        if let (Some(src), Choice::Ready(out)) = (self.c.input(&self.all), choice) {
            if w.stable_at(now, Some(out)) {
                return self.launch(&src.clone(), &out.clone(), w.before, false, true);
            }
            self.v.detail = "正在确认端口稳定性…".into();
        } else {
            w.stable_at(now, None);
            w.due = now + interval;
        }
        self.waiting = Some(w);
        Ok(())
    }
    fn stop(&mut self, reason: Option<Fault>) {
        self.waiting = None;
        let now = self.now();
        let Some(a) = &mut self.active else {
            self.idle();
            return;
        };
        if a.stop_at.is_some() {
            if reason.is_none() {
                a.fault = None
            }
            return;
        }
        a.stop_at = Some(now);
        a.fault = reason;
        a.session.cancel();
        self.v.phase = Phase::Stopping;
        self.v.status = "正在释放音频设备".into();
        self.v.detail.clear();
        if a.switched {
            a.switched = false;
            match route::restore(&self.root) {
                Ok(note) => self.log(note),
                Err(e) => {
                    let text = format!("恢复输出失败，保留路由记录。{e}");
                    a.fault = Some(text.clone().into());
                    self.log(text)
                }
            }
        }
    }
    fn save_stats(
        &mut self,
        stats: &engine::Stats,
        elapsed: u64,
        phase: &str,
        reason: Option<&str>,
    ) {
        if let Err(e) = config::write(
            &self.root.join("logs/live-state.json"),
            &stats.json(elapsed, phase, reason),
        ) {
            if !self.telemetry_error {
                self.log(e)
            }
            self.telemetry_error = true
        } else {
            self.telemetry_error = false
        }
    }
    fn finish(&mut self) {
        let Some(mut a) = self.active.take() else {
            return;
        };
        let fault_at = a.fault.as_ref().map(|_| {
            ms(a.session.start).saturating_sub(
                self.now()
                    .saturating_sub(a.stop_at.unwrap_or_else(|| self.now())),
            )
        });
        a.session.finish_trace(&self.root, fault_at);
        let stats = a.session.snapshot();
        if stats.incidents.saved + stats.incidents.failures > a.reported {
            self.log(&stats.incidents.latest);
        }
        self.save_stats(
            &stats,
            ms(a.session.start),
            "Stopped",
            a.fault.as_ref().map(|f| f.reason.as_str()),
        );
        self.v.meters = [Meter::default(); 6];
        self.log(format!(
            "结束 · 采集 {} 帧 · 编码 {} 包 · 输出 {} 包 · 欠载 {} · 耗尽 {} · 丢 AC3 {} 包 · 丢 PCM {} 帧 · 采集间断 {}",
            stats.captured,
            stats.enc.encoded_bursts,
            stats.rendered,
            stats.underruns,
            stats.empty,
            stats.enc.dropped_bursts,
            stats.enc.dropped_input_frames,
            stats.discontinuities
        ));
        self.idle();
        if let Some(f) = a.fault {
            if f.retry
                && !self.quitting
                && !a.session.test
                && !a.warned
                && !self.root.join(route::JOURNAL).exists()
                && !self.c.output.is_empty()
                && self.selected.is_none()
            {
                self.log(f.reason);
                self.wait(a.before.clone())
            } else {
                self.error(f.reason)
            }
        }
        self.pending_scan = if self.waiting.is_some() {
            None
        } else {
            Some(self.now() + 200)
        };
    }
    fn monitor(&mut self) {
        let now = self.now();
        let Some(a) = &mut self.active else { return };
        a.session.drain_trace(&self.root);
        if let Some(t) = a.stop_at {
            if a.session.ended() {
                self.finish()
            } else if self.quitting && now - t >= 9000 {
                // A stuck kernel/COM call cannot safely be detached. We have
                // already attempted role restoration and still own the lock.
                engine::exit_stalled(&self.root);
            } else if now - t >= 8000 && !a.warned {
                a.warned = true;
                self.v.detail = "驱动释放超时，保护性禁止再次打开，等待旧线程退出".into();
                self.log(self.v.detail.clone());
            }
            return;
        }
        if let Some(f) = a.session.fault() {
            self.stop(Some(f));
            return;
        }
        if a.session.ended() {
            self.stop(Some(Fault::recover("音频线程意外停止")));
            return;
        }
        let elapsed = ms(a.session.start);
        let stats = a.session.snapshot();
        if self.v.phase == Phase::Starting {
            if elapsed >= 6500 {
                self.stop(Some(Fault::recover("启动超时，仍未输出有效 AC3 包")));
                return;
            }
            if stats.real == 0 {
                return;
            }
            if !a.session.test {
                if let Err(e) = route::switch(&self.root, &a.before, &self.c.source) {
                    self.stop(Some(e.into()));
                    return;
                }
                a.switched = true;
            }
            self.v.phase = if a.session.test {
                Phase::Testing
            } else {
                Phase::Running
            };
            self.v.status = if a.session.test {
                "逐声道测试".into()
            } else {
                "5.1 运行中".into()
            };
            let device = a.device.clone();
            self.selected = None;
            if let Err(e) = self.c.remember(&device) {
                self.log(e)
            }
            self.dirty = Some(now);
            self.flush();
            self.log(stats.out_info.clone());
            self.log(format!("{} · {}", stats.cap_info, stats.pacing));
            self.log(format!(
                "输出计时 · {} · 编码写入 / 读取 · {} / {}",
                if stats.high_resolution {
                    "高精度"
                } else {
                    "普通等待"
                },
                stats.pipe_schedule[0],
                stats.pipe_schedule[1]
            ));
            return;
        }
        if now - a.last_watch >= 400 {
            a.last_watch = now;
            if let Some(reason) = a.watch.observe(stats.sample(elapsed)) {
                self.stop(Some(Fault::recover(reason)));
                return;
            }
        }
        if a.session.test && elapsed >= 18000 {
            self.stop(None);
            return;
        }
        self.v.detail = if a.session.test {
            format!(
                "{}　{:.1} / 18 秒",
                engine::NAMES[stats.channel],
                elapsed as f64 / 1000.
            )
        } else {
            format!(
                "AC3 5.1 · {} · 缓冲 {:.0} ms · 补包阈值 {:.0} ms · 记录 {} 组\n补静音 {} · 耗尽 {} · 丢 AC3 {} 包 · 丢 PCM {} 帧 · 间断 {}",
                stats.pacing,
                stats.buffer_ms,
                stats.threshold as f64 / 48.,
                stats.incidents.saved,
                stats.underruns,
                stats.empty,
                stats.enc.dropped_bursts,
                stats.enc.dropped_input_frames,
                stats.discontinuities
            )
        };
        self.v.meters = if stats.meter.is_fresh() {
            std::array::from_fn(|i| Meter {
                rms_db: stats.meter.rms_dbfs[i],
                peak_db: stats.meter.peak_dbfs[i],
            })
        } else {
            [Meter::default(); 6]
        };
        if now - a.last_save >= if self.visible { 2000 } else { 5000 } {
            a.last_save = now;
            let testing = a.session.test;
            let reports = stats.incidents.saved + stats.incidents.failures;
            if reports > a.reported {
                a.reported = reports;
                self.log(&stats.incidents.latest);
            }
            self.save_stats(
                &stats,
                elapsed,
                if testing { "Testing" } else { "Running" },
                None,
            )
        }
    }
    fn handle(&mut self, e: Event) -> Result<()> {
        if self.quitting {
            return Ok(());
        }
        match e {
            Event::Quit => {
                self.quitting = true;
                self.stop(None);
                self.flush()
            }
            Event::Stop => {
                self.stop(None);
                self.v.pending_port = None;
                self.selected = None;
                self.pending_scan = Some(self.now() + 100)
            }
            Event::DevicesChanged => self.pending_scan = Some(self.now() + 300),
            Event::Visibility(b) => self.visible = b,
            Event::Volume(n) => {
                self.c.volume = n.min(100);
                self.changed()
            }
            Event::Bass(n) => {
                self.c.bass = n.min(100);
                self.changed()
            }
            Event::BassEnabled(b) => {
                self.c.bass_enabled = b;
                self.changed()
            }
            Event::Fps(b) => {
                self.c.fps = b;
                self.changed()
            }
            Event::Autostart(b) => match platform::startup(Some(b)) {
                Ok(v) => {
                    self.v.autostart = v;
                    self.log(if v {
                        "Rust 版自启已开启"
                    } else {
                        "Rust 版自启已关闭"
                    })
                }
                Err(e) => self.log(e),
            },
            Event::Diagnose if self.report.is_none() => {
                let root = self.root.clone();
                let c = self.c.clone();
                self.report = Some(thread::spawn(move || check::diagnose(&root, &c).1));
                self.log("正在无声检查…")
            }
            _ if self.active.is_some() => (),
            Event::Restore => {
                self.idle();
                let _guard = Handle::audio()?;
                self.log(route::restore(&self.root)?);
                self.refresh()?
            }
            Event::Refresh => {
                self.selected = None;
                self.refresh()?;
                self.log("已刷新设备")
            }
            Event::SelectSource(id) => {
                self.idle();
                if self.all.iter().any(|e| e.is_source() && e.id == id) {
                    self.c.source = id;
                    self.changed();
                    self.devices(self.all.clone())
                }
            }
            Event::SelectOutput(id) => {
                self.idle();
                self.selected = self
                    .all
                    .iter()
                    .find(|e| e.is_output() && e.id == id)
                    .cloned();
                self.devices(self.all.clone())
            }
            Event::Start => self.manual(false, None)?,
            Event::ConfirmPort(id) => self.manual(false, Some(id))?,
            Event::Test => self.manual(true, None)?,
            _ => (),
        }
        Ok(())
    }
    fn run(mut self, rx: Receiver<Event>, shared: Arc<Mutex<View>>, auto: bool) {
        self.idle();
        self.log("Rust 4.1 预览版 · 确认数字输出后再启动");
        let watch = wa::DeviceWatch::new().ok();
        match platform::startup(None) {
            Ok(on) => self.v.autostart = on,
            Err(e) => self.log(format!("无法读取自启状态，{e}")),
        }
        if let Err(e) = self.refresh() {
            self.error(e)
        }
        if self.root.join(route::JOURNAL).exists() {
            match Handle::audio().and_then(|_g| route::restore(&self.root)) {
                Ok(note) => self.log(note),
                Err(e) => self.error(e),
            }
        }
        if auto && self.v.phase != Phase::Error {
            if self.c.output.is_empty() {
                self.error("首次使用请先手动确认 HD820 数字输出")
            } else {
                match Fence::read(&System) {
                    Ok(f) => self.wait(f),
                    Err(e) => self.error(e),
                }
            }
        }
        self.present(&shared);
        loop {
            let timeout = if self.active.is_some() && self.visible {
                45
            } else {
                180
            };
            let event = match rx.recv_timeout(Duration::from_millis(timeout)) {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Disconnected) => Some(Event::Quit),
                Err(_) => None,
            };
            for e in event.into_iter().chain(rx.try_iter().take(100)) {
                if let Err(e) = self.handle(e) {
                    self.error(e)
                }
            }
            if watch.as_ref().is_some_and(|w| w.take_changed()) {
                self.pending_scan = Some(self.now() + 300)
            }
            self.monitor();
            let now = self.now();
            if !self.quitting && self.active.is_none() {
                if self.pending_scan.is_some_and(|t| now >= t) {
                    self.pending_scan = None;
                    if let Some(w) = &mut self.waiting {
                        w.due = now.max(w.earliest);
                        w.stable = None
                    } else if let Err(e) = self.refresh() {
                        self.error(e)
                    }
                }
                if let Err(e) = self.retry() {
                    self.error(e)
                }
            }
            if self.dirty.is_some_and(|t| now >= t) {
                self.flush()
            }
            if self.report.as_ref().is_some_and(|j| j.is_finished()) {
                self.v.report = self.report.take().and_then(|j| j.join().ok())
            }
            self.v.exit = self.quitting && self.active.is_none() && self.report.is_none();
            self.present(&shared);
            if self.v.exit {
                break;
            }
        }
    }
}
pub fn run(root: PathBuf, c: Settings, background: bool, auto: bool) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let view = Arc::new(Mutex::new(View::default()));
    let front = Front {
        tx: tx.clone(),
        view: view.clone(),
        show: Handle::event(platform::SHOW)?,
        quit: Handle::event(platform::EXIT)?,
    };
    let actor = thread::Builder::new()
        .name("HD820 supervisor".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                App::new(root, c).run(rx, view.clone(), auto)
            }));
            if result.is_err() {
                lock(&view).exit = true;
                return Err("控制线程异常退出".to_string());
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    let ui = hd820_ui::run(front, background);
    let _ = tx.send(Event::Quit);
    actor.join().map_err(|_| "控制线程异常退出")??;
    ui
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fake;
    impl route::Policy for Fake {
        fn get(&self, _: wa::Role) -> Result<String> {
            Ok("{0.0.0.00000000}.{00000000-0000-0000-0000-000000000012}".into())
        }
        fn set(&mut self, _: wa::Role, _: &str) -> Result<()> {
            panic!("test must not change defaults")
        }
    }
    #[test]
    fn replug_requires_two_matching_observations() {
        let mut w = Waiting {
            before: Fence::read(&Fake).unwrap(),
            due: 0,
            earliest: 0,
            since: 0,
            stable: None,
        };
        let mut e = Endpoint {
            id: "a".into(),
            ..Default::default()
        };
        assert!(!w.stable_at(0, Some(&e)));
        assert!(!w.stable_at(649, Some(&e)));
        assert!(w.stable_at(650, Some(&e)));
        assert!(!w.stable_at(700, None));
        assert!(!w.stable_at(2000, Some(&e)));
        e.id = "different".into();
        assert!(!w.stable_at(2800, Some(&e)));
        e.driver_section = "changed".into();
        assert!(!w.stable_at(3700, Some(&e)));
        assert!(w.stable_at(4350, Some(&e)));
    }
    #[test]
    fn cancel_and_quit_disarm_recovery() {
        let mut a = App::new(PathBuf::new(), Settings::default());
        a.wait(Fence::read(&Fake).unwrap());
        a.handle(Event::Stop).unwrap();
        assert!(a.waiting.is_none() && a.v.phase == Phase::Idle);
        a.wait(Fence::read(&Fake).unwrap());
        a.handle(Event::Quit).unwrap();
        a.handle(Event::Start).unwrap();
        assert!(a.quitting && a.active.is_none() && a.waiting.is_none());
    }
}
