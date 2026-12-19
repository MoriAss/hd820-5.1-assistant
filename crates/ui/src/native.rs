//! Single-threaded Win32 bridge. The owning Box outlives both native windows.
//! Windows can call back inside e.g. SendMessageW, so GWLP_USERDATA only ever
//! yields a shared reference. Never hold a mutable RefCell borrow across Win32.
use super::*;
use std::{
    cell::{Cell, RefCell},
    mem::size_of,
    ptr::{null, null_mut},
    time::Instant,
};
use windows_sys::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::*, HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
};

mod controls;
mod draw;
mod tray;
use draw::Fonts;

const CLASS: PCWSTR = w!("HD820.Rust.Panel");
const TITLE: &str = concat!(
    "HD820 游戏 5.1 助手 · Rust 预览版 v",
    env!("CARGO_PKG_VERSION")
);
const TICK: usize = 1;
const ANIMATE: usize = 2;
const CHANGED: usize = 3;
const TRAY: u32 = WM_APP + 1;

const SOURCE: usize = 110;
const OUTPUT: usize = 111;
const AUTOSTART: usize = 112;
const VOL: usize = 113;
const BASS: usize = 114;
const BOOST: usize = 115;
const FPS: usize = 116;
const START: usize = 117;
const STOP: usize = 118;
const TEST: usize = 119;
const REFRESH: usize = 120;
const RESTORE: usize = 121;
const CHECK: usize = 122;
const LOG: usize = 123;
const OPEN: usize = 124;
const QUIT: usize = 125;
const BODY: usize = 126;
const COPY: usize = 127;
const CLOSE: usize = 128;
const MIN_CONTENT: i32 = 796;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn win_error(action: &str) -> String {
    format!("{action}失败。{}", std::io::Error::last_os_error())
}

unsafe fn client(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    GetClientRect(hwnd, &mut r);
    r
}

unsafe fn window_area() -> RECT {
    let mut r = RECT::default();
    if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut r as *mut RECT).cast(), 0) == 0 {
        r.right = GetSystemMetrics(SM_CXSCREEN);
        r.bottom = GetSystemMetrics(SM_CYSCREEN);
    }
    r
}

#[derive(Default)]
struct Window {
    hwnd: Cell<HWND>,
    report: Cell<HWND>,
    dpi: Cell<i32>,
    scroll: Cell<i32>,
    layout_busy: Cell<bool>,
    fonts: Cell<Fonts>,
    icon: Cell<HICON>,
    view: RefCell<View>,
    sources: RefCell<Vec<Device>>,
    outputs: RefCell<Vec<Device>>,
    levels: Cell<[Levels; 6]>,
    queue: RefCell<Vec<Event>>,
    dirty: Cell<bool>,
    animating: Cell<bool>,
    taskbar: Cell<u32>,
    tray_added: Cell<bool>,
    popup: Cell<bool>,
    quitting: Cell<bool>,
    report_text: RefCell<Option<String>>,
}

impl Window {
    fn px(&self, dip: i32) -> i32 {
        (dip * self.dpi.get() + 48) / 96
    }
    fn dip(&self, px: i32) -> i32 {
        (px * 96 + self.dpi.get() / 2) / self.dpi.get()
    }
    fn queue(&self, e: Event) {
        let mut queue = self.queue.borrow_mut();
        // Menu tracking and modal questions run nested Win32 message loops.
        // A delayed tick is sufficient after the menu closes.
        if e != Event::Tick || queue.last() != Some(&e) {
            queue.push(e);
        }
    }

    unsafe fn create() -> Result<Box<Self>, String> {
        if InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
            dwICC: ICC_BAR_CLASSES,
        }) == 0
        {
            return Err(win_error("初始化控件"));
        }
        let instance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance,
            lpszClassName: CLASS,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(win_error("注册窗口"));
        }

        let s = Box::new(Self::default());
        s.dpi.set(GetDpiForSystem().max(96) as i32);
        s.taskbar.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let screen = window_area();
        let width = s.px(856).min(screen.right - screen.left);
        let height = s.px(918).min(screen.bottom - screen.top);
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            CLASS,
            wide(TITLE).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            (screen.left + screen.right - width) / 2,
            (screen.top + screen.bottom - height) / 2,
            width,
            height,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err(win_error("创建主窗口"));
        }
        s.hwnd.set(hwnd);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&*s as *const Self) as isize);
        s.dpi.set(GetDpiForWindow(hwnd).max(96) as i32);
        s.init_icon();
        s.make_controls()?;
        s.refresh_fonts();
        s.layout();
        Ok(s)
    }

    unsafe fn visible(&self) -> bool {
        IsWindowVisible(self.hwnd.get()) != 0 && IsIconic(self.hwnd.get()) == 0
    }

    unsafe fn reveal(&self) {
        let hwnd = self.hwnd.get();
        ShowWindow(
            hwnd,
            if IsIconic(hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            },
        );
        SetForegroundWindow(hwnd);
    }

    unsafe fn present(&self, mut next: View, elapsed: f32, initial: bool, control_event: bool) {
        if std::mem::take(&mut next.show) && !self.quitting.get() {
            self.reveal();
        }
        if let Some(text) = next.report.take() {
            self.report_text.replace(Some(text));
        }
        let visible = self.visible();
        let active = visible && next.phase.active();
        if self.animating.replace(active) != active {
            if active {
                SetTimer(self.hwnd.get(), ANIMATE, 50, None);
            } else {
                KillTimer(self.hwnd.get(), ANIMATE);
            }
        }
        let mut levels = self.levels.get();
        for (i, level) in levels.iter_mut().enumerate() {
            level.update(
                if active {
                    next.meters[i]
                } else {
                    Meter::default()
                },
                elapsed,
            );
        }
        let meter_changed = self.levels.replace(levels) != levels;
        let old = self.view.replace(next);
        let current = self.view.borrow();
        let status_changed = current.phase != old.phase || current.pending_port != old.pending_port;
        if initial || status_changed {
            self.update_tray(!visible && status_changed);
        }
        if visible {
            // Meter ticks should not rewrite native controls or build device lists.
            if initial
                || control_event
                || status_changed
                || current.log != old.log
                || current.sources != old.sources
                || current.outputs != old.outputs
                || current.source_id != old.source_id
                || current.output_id != old.output_id
                || current.autostart != old.autostart
                || current.fps != old.fps
                || current.bass_enabled != old.bass_enabled
                || current.volume != old.volume
                || current.bass != old.bass
            {
                self.sync_controls(&current, &old, initial);
            }
            if initial
                || current.status != old.status
                || current.detail != old.detail
                || current.phase != old.phase
                || current.volume != old.volume
                || current.bass != old.bass
                || current.bass_enabled != old.bass_enabled
                || current.pending_port != old.pending_port
            {
                InvalidateRect(self.hwnd.get(), null(), 0);
            } else if meter_changed {
                let mut r = client(self.hwnd.get());
                r.top = self.px(430) - self.scroll.get();
                r.bottom = self.px(619) - self.scroll.get();
                InvalidateRect(self.hwnd.get(), &r, 0);
            }
            let text = self.report_text.take();
            if let Some(text) = text {
                if !self.quitting.get() {
                    self.show_report(&text);
                }
            }
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            // Detach both shared callback pointers before exclusive teardown.
            for hwnd in [self.hwnd.get(), self.report.get()] {
                if !hwnd.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
            }
            self.remove_tray();
            if !self.hwnd.get().is_null() {
                DestroyWindow(self.hwnd.get());
            }
            if !self.icon.get().is_null() {
                DestroyIcon(self.icon.get());
            }
            self.fonts.get().release();
        }
    }
}

struct DpiGuard(DPI_AWARENESS_CONTEXT);
impl Drop for DpiGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

/// Run on the controller's UI thread until it returns View::exit. A background
/// start never shows a window unless the system tray is unavailable.
pub fn run(controller: impl Controller + 'static, background: bool) -> Result<(), String> {
    unsafe {
        let _dpi = DpiGuard(SetThreadDpiAwarenessContext(
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        ));
        let s = Window::create()?;
        let hwnd = s.hwnd.get();
        s.add_tray();
        if !background || !s.tray_added.get() {
            ShowWindow(hwnd, SW_SHOW);
        }
        pump(&s, controller)
    }
}

unsafe fn pump(s: &Window, mut controller: impl Controller) -> Result<(), String> {
    let hwnd = s.hwnd.get();
    if SetTimer(hwnd, TICK, 400, None) == 0 {
        return Err(win_error("启动界面计时器"));
    }
    let mut was_visible = None;
    let mut sampled = Instant::now();
    let mut msg = MSG::default();
    loop {
        let visible = s.visible();
        let visibility_changed = was_visible != Some(visible);
        if visibility_changed {
            controller.on_event(Event::Visibility(visible));
            was_visible = Some(visible);
        }
        let events = s.queue.take();
        let dirty = s.dirty.replace(false);
        if visibility_changed || dirty || !events.is_empty() {
            let control_event = !events.is_empty();
            for event in events {
                controller.on_event(event);
            }
            let view = controller.snapshot();
            if view.exit {
                return Ok(());
            }
            s.present(
                view,
                sampled.elapsed().as_secs_f32(),
                visibility_changed,
                control_event,
            );
            sampled = Instant::now();
        }
        match GetMessageW(&mut msg, null_mut(), 0, 0) {
            -1 => return Err(win_error("读取窗口消息")),
            0 => {
                s.request_quit();
                continue;
            }
            _ => {}
        }
        let report = s.report.get();
        let target = if !report.is_null() && (msg.hwnd == report || IsChild(report, msg.hwnd) != 0)
        {
            report
        } else {
            hwnd
        };
        if IsDialogMessageW(target, &msg) == 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Window;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, message, wp, lp);
    }
    // SAFETY: assigned after CreateWindowExW, cleared before the Box drops.
    let s = &*ptr;
    if message == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        if hwnd == s.report.get() {
            s.report.set(null_mut());
        } else {
            s.hwnd.set(null_mut());
        }
        return DefWindowProcW(hwnd, message, wp, lp);
    }
    if hwnd == s.report.get() {
        return s.report_proc(hwnd, message, wp, lp);
    }
    match message {
        WM_CLOSE => {
            if s.tray_added.get() {
                if !s.report.get().is_null() {
                    DestroyWindow(s.report.get());
                }
                ShowWindow(hwnd, SW_HIDE);
            } else {
                s.request_quit();
            }
        }
        WM_QUERYENDSESSION => {
            s.request_quit();
            return 1;
        }
        WM_TIMER => match wp {
            TICK => s.queue(Event::Tick),
            ANIMATE => s.dirty.set(true),
            CHANGED if !s.popup.get() && !s.dropdown_open() => {
                KillTimer(hwnd, CHANGED);
                s.queue(Event::DevicesChanged);
            }
            _ => {}
        },
        WM_DEVICECHANGE if matches!(wp, 7 | 0x8000 | 0x8004) => {
            SetTimer(hwnd, CHANGED, 850, None);
            return 1;
        }
        WM_GETMINMAXINFO => {
            let sizes = &mut *(lp as *mut MINMAXINFO);
            sizes.ptMinTrackSize.x = s.px(704);
            sizes.ptMinTrackSize.y = s.px(464);
        }
        WM_SIZE if wp != SIZE_MINIMIZED as usize => s.layout(),
        WM_DPICHANGED => {
            let rect = &*(lp as *const RECT);
            s.dpi.set((wp as i32 & 0xffff).max(96));
            s.refresh_fonts();
            SetWindowPos(
                hwnd,
                null_mut(),
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            s.layout();
        }
        WM_VSCROLL => s.scroll_command((wp & 0xffff) as i32),
        WM_MOUSEWHEEL => s.scroll_to(s.scroll.get() - s.px(54) * ((wp >> 16) as i16 as i32) / 120),
        WM_COMMAND => s.command(wp & 0xffff, (wp >> 16) as u32),
        WM_HSCROLL if lp != 0 => s.slider(lp as HWND),
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            SetBkColor(wp as HDC, 0xffffff);
            SetTextColor(wp as HDC, draw::INK);
            return GetStockObject(WHITE_BRUSH) as isize;
        }
        WM_DRAWITEM if lp != 0 => {
            let item = &*(lp as *const DRAWITEMSTRUCT);
            if wp == SOURCE || wp == OUTPUT {
                s.draw_combo(item);
            } else {
                s.draw_button(item);
            }
            return 1;
        }
        WM_ERASEBKGND => return 1,
        WM_PRINTCLIENT => s.paint(wp as HDC),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            s.paint(dc);
            EndPaint(hwnd, &ps);
        }
        TRAY => match lp as u32 {
            WM_LBUTTONDBLCLK | NIN_BALLOONUSERCLICK => s.reveal(),
            WM_RBUTTONUP => s.tray_menu(),
            _ => {}
        },
        _ if s.taskbar.get() != 0 && message == s.taskbar.get() => s.add_tray(),
        _ => return DefWindowProcW(hwnd, message, wp, lp),
    }
    0
}

#[cfg(test)]
mod tests;
