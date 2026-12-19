//! Real Win32 controls kept hidden. The tests do not start a controller, add a
//! tray icon, open audio devices, copy anything or write any preferences.
use super::*;

fn fixture() -> View {
    View {
        sources: vec![Device { id: "a".into(), label: "Voicemeeter Input  ·  5.1 虚拟音频设备".into() }],
        outputs: vec![Device { id: "b".into(), label: "数字输出  ·  USB Audio Device  ·  S/PDIF".into() }],
        source_id: "a".into(), output_id: "b".into(),
        phase: Phase::Running, status: "游戏 5.1 正在运行".into(),
        detail: "AC3 5.1 · WASAPI 事件 · 缓冲 96 ms · 补包阈值 20 ms · 记录 0 组\n补静音 0 · 耗尽 0 · 丢 AC3 0 包 · 丢 PCM 0 帧 · 间断 1".into(),
        volume: 70, bass: 45, fps: true, bass_enabled: false,
        meters: [-22., -24., -32., -36., -29., -27.].map(|value| Meter { rms_db:value, peak_db:value+9. }),
        log: "12:01:20  USB 数字输出已连接\n12:01:21  AC3 5.1 / 640 kbps / 48 kHz\n12:01:21  已启动。".into(),
        ..View::default()
    }
}

unsafe fn render(s: &Window, v: View) {
    let mut levels = [Levels::default(); 6];
    for (l, m) in levels.iter_mut().zip(v.meters) {
        l.update(
            Meter {
                rms_db: m.rms_db,
                peak_db: m.peak_db + 4.,
            },
            0.05,
        );
        l.update(m, 0.2);
    }
    s.levels.set(levels);
    let old = s.view.replace(v);
    s.sync_controls(&s.view.borrow(), &old, true);
    let hwnd = s.hwnd.get();
    let client_rect = client(hwnd);
    let screen = GetDC(hwnd);
    let dc = CreateCompatibleDC(screen);
    let bitmap = CreateCompatibleBitmap(screen, client_rect.right, client_rect.bottom);
    assert!(!dc.is_null() && !bitmap.is_null());
    let previous = SelectObject(dc, bitmap);
    SendMessageW(
        hwnd,
        WM_PRINT,
        dc as _,
        (PRF_CLIENT | PRF_CHILDREN | PRF_ERASEBKGND) as _,
    );
    let loading = GetPixel(dc, s.px(30), s.px(440));
    assert_eq!(loading, 0xffffff);
    SelectObject(dc, previous);
    DeleteObject(bitmap);
    DeleteDC(dc);
    ReleaseDC(hwnd, screen);
    assert!(!s.visible());
}

#[test]
fn hidden_panel_uses_real_controls_and_stable_ids() {
    unsafe {
        let s = Window::create().unwrap();
        assert!(!s.icon.get().is_null());
        let hwnd = s.hwnd.get();
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            s.px(856),
            s.px(918),
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
        );
        s.layout();
        let mut v = fixture();
        render(&s, v.clone());
        assert_eq!(IsWindowEnabled(s.ctrl(START)), 0);
        assert_eq!(IsWindowEnabled(s.ctrl(OUTPUT)), 0);
        assert_eq!(IsWindowEnabled(s.ctrl(BASS)), 0);
        SendMessageW(s.ctrl(STOP), BM_CLICK, 0, 0);
        assert_eq!(s.queue.take(), [Event::Stop]);
        SendMessageW(s.ctrl(BOOST), BM_CLICK, 0, 0);
        assert_eq!(s.queue.take(), [Event::BassEnabled(true)]);

        v.phase = Phase::Waiting;
        v.status = "检测到新的 USB 端口".into();
        v.detail = "请核对连接 HD820 的数字输出。确认前不会发送 AC3。".into();
        v.pending_port = Some(v.outputs[0].clone());
        v.output_id.clear();
        v.meters = [Meter::default(); 6];
        render(&s, v);
        assert_ne!(IsWindowEnabled(s.ctrl(START)), 0);
        assert_eq!(IsWindowEnabled(s.ctrl(TEST)), 0);
        assert_eq!(SendMessageW(s.ctrl(OUTPUT), CB_GETCURSEL, 0, 0), 0);
        SendMessageW(s.ctrl(OUTPUT), CB_SETCURSEL, 1, 0);
        s.command(OUTPUT, CBN_SELCHANGE);
        assert_eq!(s.queue.take(), [Event::SelectOutput("b".into())]);
        SendMessageW(hwnd, WM_DEVICECHANGE, 7, 0);
        assert!(s.queue.take().is_empty());
        SendMessageW(hwnd, WM_TIMER, CHANGED, 0);
        assert_eq!(s.queue.take(), [Event::DevicesChanged]);
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            s.px(714),
            s.px(510),
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
        );
        s.layout();
        s.scroll_command(SB_BOTTOM);
        assert!(s.scroll.get() > 0);
        let mut log = RECT::default();
        GetWindowRect(s.ctrl(LOG), &mut log);
        let mut corner = POINT {
            x: log.right,
            y: log.bottom,
        };
        ScreenToClient(hwnd, &mut corner);
        assert!(corner.y <= client(hwnd).bottom && corner.x <= client(hwnd).right);
        s.scroll_command(SB_TOP);
        assert_eq!(s.scroll.get(), 0);
        s.request_quit();
        s.request_quit();
        assert_eq!(s.queue.take(), [Event::Quit]);
        assert_ne!(IsWindow(hwnd), 0);
        drop(s);
        assert_eq!(IsWindow(hwnd), 0);
    }
}

#[test]
fn hidden_pump_waits_for_controller_release() {
    struct Mock<'a>(&'a mut Vec<Event>);
    impl Controller for Mock<'_> {
        fn on_event(&mut self, event: Event) {
            self.0.push(event);
        }
        fn snapshot(&mut self) -> View {
            View {
                exit: self.0.contains(&Event::Tick),
                ..View::default()
            }
        }
    }
    unsafe {
        let s = Window::create().unwrap();
        let mut events = Vec::new();
        PostMessageW(s.hwnd.get(), WM_COMMAND, QUIT, 0);
        PostMessageW(s.hwnd.get(), WM_TIMER, TICK, 0);
        pump(&s, Mock(&mut events)).unwrap();
        assert_eq!(events, [Event::Visibility(false), Event::Quit, Event::Tick]);
        assert!(!s.visible());
    }
}
