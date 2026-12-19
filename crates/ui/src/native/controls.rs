use super::*;

// TBM_GETPOS is a macro alias omitted by windows-sys.
const TBM_GETPOS: u32 = WM_USER;

unsafe fn child(
    parent: HWND,
    id: usize,
    class: PCWSTR,
    name: &str,
    style: u32,
) -> Result<HWND, String> {
    let hwnd = CreateWindowExW(
        0,
        class,
        wide(name).as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | style,
        0,
        0,
        0,
        0,
        parent,
        id as HMENU,
        GetModuleHandleW(null()),
        null(),
    );
    if hwnd.is_null() {
        Err(win_error("创建控件"))
    } else {
        Ok(hwnd)
    }
}

unsafe fn set_text(hwnd: HWND, text: &str) {
    SetWindowTextW(hwnd, wide(text).as_ptr());
}

unsafe fn enable(hwnd: HWND, yes: bool) {
    if (IsWindowEnabled(hwnd) != 0) != yes {
        EnableWindow(hwnd, i32::from(yes));
    }
}

unsafe fn checked(hwnd: HWND, value: bool) {
    let desired = isize::from(value);
    if SendMessageW(hwnd, BM_GETCHECK, 0, 0) != desired {
        SendMessageW(hwnd, BM_SETCHECK, desired as usize, 0);
    }
}

unsafe fn slider_position(hwnd: HWND, amount: u8) {
    let pos = amount.min(100) as isize;
    if SendMessageW(hwnd, TBM_GETPOS, 0, 0) != pos {
        SendMessageW(hwnd, TBM_SETPOS, 1, pos);
    }
}

unsafe fn sync_combo(
    handle: HWND,
    list: &RefCell<Vec<Device>>,
    items: &[Device],
    id: &str,
    hint: &str,
) {
    if SendMessageW(handle, CB_GETDROPPEDSTATE, 0, 0) != 0 {
        return;
    }
    // Keep stable identifiers alongside the labels actually shown to the user.
    let index = items.iter().position(|item| item.id == id);
    let mut display = items.to_owned();
    let selected = if let Some(index) = index {
        index
    } else {
        display.insert(
            0,
            Device {
                id: String::new(),
                label: hint.to_owned(),
            },
        );
        0
    };
    if *list.borrow() != display {
        SendMessageW(handle, WM_SETREDRAW, 0, 0);
        SendMessageW(handle, CB_RESETCONTENT, 0, 0);
        for entry in &display {
            SendMessageW(
                handle,
                CB_ADDSTRING,
                0,
                wide(&entry.label).as_ptr() as isize,
            );
        }
        list.replace(display);
        SendMessageW(handle, WM_SETREDRAW, 1, 0);
        InvalidateRect(handle, null(), 1);
    }
    if SendMessageW(handle, CB_GETCURSEL, 0, 0) != selected as isize {
        SendMessageW(handle, CB_SETCURSEL, selected, 0);
    }
}

impl Window {
    pub(super) unsafe fn ctrl(&self, id: usize) -> HWND {
        GetDlgItem(self.hwnd.get(), id as i32)
    }

    pub(super) unsafe fn make_controls(&self) -> Result<(), String> {
        let main = self.hwnd.get();
        for id in [SOURCE, OUTPUT] {
            child(
                main,
                id,
                WC_COMBOBOXW,
                "",
                WS_VSCROLL
                    | (CBS_DROPDOWNLIST
                        | CBS_NOINTEGRALHEIGHT
                        | CBS_OWNERDRAWFIXED
                        | CBS_HASSTRINGS) as u32,
            )?;
        }
        child(
            main,
            AUTOSTART,
            WC_BUTTONW,
            "登录后自启",
            BS_AUTOCHECKBOX as u32,
        )?;
        for (id, name) in [
            (REFRESH, "刷新设备"),
            (START, "启动游戏 5.1"),
            (STOP, "停止并恢复输出"),
            (TEST, "逐声道测试"),
            (RESTORE, "恢复原输出"),
            (CHECK, "无声检查"),
        ] {
            child(main, id, WC_BUTTONW, name, BS_OWNERDRAW as u32)?;
        }
        for id in [VOL, BASS] {
            let slider = child(main, id, TRACKBAR_CLASSW, "", TBS_NOTICKS)?;
            SendMessageW(slider, TBM_SETRANGEMAX, 1, 100);
        }
        child(
            main,
            BOOST,
            WC_BUTTONW,
            "补充低音  80 Hz",
            BS_AUTOCHECKBOX as u32,
        )?;
        child(main, FPS, WC_BUTTONW, "FPS 低延迟", BS_AUTOCHECKBOX as u32)?;
        child(
            main,
            LOG,
            WC_EDITW,
            "",
            WS_VSCROLL | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32,
        )?;
        Ok(())
    }

    pub(super) unsafe fn refresh_fonts(&self) {
        let fonts = Fonts::new(self);
        let previous = self.fonts.replace(fonts);
        for id in SOURCE..=LOG {
            let font = if id == LOG { fonts.small } else { fonts.body };
            let ctrl = self.ctrl(id);
            SendMessageW(ctrl, WM_SETFONT, font as usize, 1);
            if id == SOURCE || id == OUTPUT {
                SendMessageW(ctrl, CB_SETITEMHEIGHT, usize::MAX, self.px(24) as isize);
                SendMessageW(ctrl, CB_SETITEMHEIGHT, 0, self.px(26) as isize);
            }
        }
        if !self.report.get().is_null() {
            for id in BODY..=CLOSE {
                SendMessageW(
                    GetDlgItem(self.report.get(), id as i32),
                    WM_SETFONT,
                    fonts.body as usize,
                    1,
                );
            }
        }
        previous.release();
    }

    pub(super) unsafe fn layout(&self) {
        if self.layout_busy.replace(true) {
            return;
        }
        let main = self.hwnd.get();
        let height = client(main).bottom;
        let full = height.max(self.px(MIN_CONTENT));
        let scroll = self.scroll.get().clamp(0, full - height);
        self.scroll.set(scroll);
        SetScrollInfo(
            main,
            SB_VERT,
            &SCROLLINFO {
                cbSize: size_of::<SCROLLINFO>() as _,
                fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                nMax: full - 1,
                nPage: height as _,
                nPos: scroll,
                ..Default::default()
            },
            1,
        );
        let width = self.dip(client(main).right);
        let place = |id, x, y, w, h| {
            MoveWindow(
                self.ctrl(id),
                self.px(x),
                self.px(y) - scroll,
                self.px(w),
                self.px(h),
                1,
            );
        };
        place(AUTOSTART, width - 254, 86, 112, 24);
        place(REFRESH, width - 132, 82, 96, 31);
        place(SOURCE, 148, 120, width - 184, 248);
        place(OUTPUT, 148, 161, width - 184, 248);
        let unit = width - 112;
        let mut left = 36;
        for (id, percentage) in [
            (START, 24),
            (STOP, 24),
            (TEST, 19),
            (RESTORE, 18),
            (CHECK, 15),
        ] {
            let w = if id == CHECK {
                width - 36 - left
            } else {
                unit * percentage / 100
            };
            place(id, left, 236, w, 40);
            left += w + 10;
        }
        place(BOOST, width - 328, 311, 156, 24);
        place(FPS, width - 154, 311, 118, 24);
        place(VOL, 143, 343, width - 243, 28);
        place(BASS, 143, 378, width - 243, 28);
        place(LOG, 36, 720, width - 72, self.dip(full) - 750);
        self.layout_busy.set(false);
        InvalidateRect(main, null(), 0);
    }

    pub(super) unsafe fn scroll_command(&self, direction: i32) {
        let mut info = SCROLLINFO {
            cbSize: size_of::<SCROLLINFO>() as _,
            fMask: SIF_ALL,
            ..Default::default()
        };
        GetScrollInfo(self.hwnd.get(), SB_VERT, &mut info);
        self.scroll_to(match direction {
            SB_TOP => 0,
            SB_BOTTOM => info.nMax,
            SB_PAGEUP => info.nPos - info.nPage as i32,
            SB_PAGEDOWN => info.nPos + info.nPage as i32,
            SB_LINEUP => info.nPos - self.px(32),
            SB_LINEDOWN => info.nPos + self.px(32),
            SB_THUMBPOSITION | SB_THUMBTRACK => info.nTrackPos,
            _ => return,
        });
    }

    pub(super) unsafe fn scroll_to(&self, next: i32) {
        let max = (self.px(MIN_CONTENT) - client(self.hwnd.get()).bottom).max(0);
        let next = next.clamp(0, max);
        if self.scroll.replace(next) != next {
            self.layout();
        }
    }

    pub(super) unsafe fn dropdown_open(&self) -> bool {
        [SOURCE, OUTPUT]
            .iter()
            .any(|id| SendMessageW(self.ctrl(*id), CB_GETDROPPEDSTATE, 0, 0) != 0)
    }

    pub(super) unsafe fn sync_controls(&self, v: &View, old: &View, initial: bool) {
        let ready = !self.quitting.get();
        let can_edit = ready && v.editable();
        for (id, state) in [
            (SOURCE, can_edit),
            (OUTPUT, can_edit),
            (AUTOSTART, ready && !v.phase.busy()),
            (REFRESH, can_edit),
            (RESTORE, can_edit),
            (CHECK, ready && !v.phase.busy()),
            (START, ready && v.can_start(false)),
            (STOP, ready && v.can_stop()),
            (TEST, ready && v.can_start(true)),
            (VOL, ready),
            (BOOST, ready),
            (FPS, ready),
            (BASS, ready && v.bass_enabled),
        ] {
            enable(self.ctrl(id), state);
        }
        if initial || old.start_label() != v.start_label() {
            set_text(self.ctrl(START), v.start_label());
        }
        if initial || old.stop_label() != v.stop_label() {
            set_text(self.ctrl(STOP), v.stop_label());
        }
        let output_hint = if let Some(port) = &v.pending_port {
            format!("新 USB 端口 · {}（待确认）", port.label)
        } else if !v.output_id.is_empty() {
            "已选数字输出离线，请重新接入或选择设备".into()
        } else {
            "请确认并选择连接 HD820 的数字输出".into()
        };
        sync_combo(
            self.ctrl(SOURCE),
            &self.sources,
            &v.sources,
            &v.source_id,
            "请选择 5.1 虚拟入口",
        );
        sync_combo(
            self.ctrl(OUTPUT),
            &self.outputs,
            &v.outputs,
            if v.pending_port.is_some() {
                ""
            } else {
                &v.output_id
            },
            &output_hint,
        );
        checked(self.ctrl(AUTOSTART), v.autostart);
        checked(self.ctrl(BOOST), v.bass_enabled);
        checked(self.ctrl(FPS), v.fps);
        slider_position(self.ctrl(VOL), v.volume);
        slider_position(self.ctrl(BASS), v.bass);
        if initial || v.log != old.log {
            let log = self.ctrl(LOG);
            let start = v.log.char_indices().rev().nth(65535).map_or(0, |(i, _)| i);
            let text = v.log[start..].replace("\r\n", "\n").replace('\n', "\r\n");
            set_text(log, &text);
            let end = GetWindowTextLengthW(log);
            SendMessageW(log, EM_SETSEL, end as _, end as _);
            SendMessageW(log, EM_SCROLLCARET, 0, 0);
        }
    }

    pub(super) unsafe fn slider(&self, hwnd: HWND) {
        if self.quitting.get() || IsWindowEnabled(hwnd) == 0 {
            return;
        }
        let value = SendMessageW(hwnd, TBM_GETPOS, 0, 0).clamp(0, 100) as u8;
        if hwnd == self.ctrl(VOL) {
            self.queue(Event::Volume(value));
        } else if hwnd == self.ctrl(BASS) {
            self.queue(Event::Bass(value));
        }
    }

    pub(super) unsafe fn command(&self, id: usize, code: u32) {
        if id == OPEN {
            self.reveal();
            return;
        }
        if id == QUIT {
            self.request_quit();
            return;
        }
        if id == IDCANCEL as usize {
            PostMessageW(self.hwnd.get(), WM_CLOSE, 0, 0);
            return;
        }
        if self.quitting.get() || self.popup.get() {
            return;
        }
        let v = self.view.borrow();
        if id == SOURCE || id == OUTPUT {
            if code == CBN_CLOSEUP {
                // A deferred device scan may have changed the model while open.
                self.queue(Event::Tick);
            }
            if code != CBN_SELCHANGE || !v.editable() {
                return;
            }
            let idx = SendMessageW(self.ctrl(id), CB_GETCURSEL, 0, 0) as usize;
            let list = if id == SOURCE {
                self.sources.borrow()
            } else {
                self.outputs.borrow()
            };
            if let Some(device) = list.get(idx).filter(|item| !item.id.is_empty()) {
                self.queue(if id == SOURCE {
                    Event::SelectSource(device.id.clone())
                } else {
                    Event::SelectOutput(device.id.clone())
                });
            }
            return;
        }
        if code != BN_CLICKED {
            return;
        }
        let check = || SendMessageW(self.ctrl(id), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
        let event = match id {
            START if v.can_start(false) => {
                if let Some(port) = &v.pending_port {
                    let message = wide(&format!(
                        "Windows 为同型号声卡分配了新编号。\r\n\r\n{}\r\n\r\n\
                        确认这是连接 HD820 的数字输出吗？确认后将启动 5.1，连接成功后记住此端口。",
                        port.label
                    ));
                    if !self.visible() {
                        self.reveal();
                    }
                    self.popup.set(true);
                    let answer = MessageBoxW(
                        self.hwnd.get(),
                        message.as_ptr(),
                        w!("确认新的 HD820 端口"),
                        MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                    );
                    self.popup.set(false);
                    if answer != IDYES || self.quitting.get() {
                        return;
                    }
                    Event::ConfirmPort(port.id.clone())
                } else {
                    Event::Start
                }
            }
            STOP if v.can_stop() => Event::Stop,
            TEST if v.can_start(true) => Event::Test,
            RESTORE if v.editable() => Event::Restore,
            REFRESH if v.editable() => Event::Refresh,
            CHECK if !v.phase.busy() => Event::Diagnose,
            AUTOSTART if !v.phase.busy() => Event::Autostart(check()),
            BOOST => Event::BassEnabled(check()),
            FPS => Event::Fps(check()),
            _ => return,
        };
        self.queue(event);
    }

    // Modeless, so a lengthy report never blocks recovery ticks or a stop request.
    pub(super) unsafe fn show_report(&self, text: &str) {
        if self.report.get().is_null() {
            let screen = window_area();
            let w = self.px(752).min(screen.right - screen.left);
            let h = self.px(558).min(screen.bottom - screen.top);
            let hwnd = CreateWindowExW(
                WS_EX_CONTROLPARENT,
                CLASS,
                w!("HD820 无声检查"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                (screen.left + screen.right - w) / 2,
                (screen.top + screen.bottom - h) / 2,
                w,
                h,
                self.hwnd.get(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            if hwnd.is_null() {
                return;
            }
            self.report.set(hwnd);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, self as *const Self as isize);
            let edit =
                WS_VSCROLL | WS_HSCROLL | (ES_MULTILINE | ES_READONLY | ES_AUTOHSCROLL) as u32;
            for (id, class, label, style) in [
                (BODY, WC_EDITW, "", edit),
                (COPY, WC_BUTTONW, "复制报告", 0),
                (CLOSE, WC_BUTTONW, "关闭", 0),
            ] {
                let Ok(control) = child(hwnd, id, class, label, style) else {
                    DestroyWindow(hwnd);
                    return;
                };
                SendMessageW(control, WM_SETFONT, self.fonts.get().body as _, 1);
            }
            SendMessageW(hwnd, WM_SIZE, 0, 0);
        }
        let hwnd = self.report.get();
        let body = GetDlgItem(hwnd, BODY as i32);
        set_text(body, &text.replace("\r\n", "\n").replace('\n', "\r\n"));
        ShowWindow(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd);
        SetFocus(body);
    }

    pub(super) unsafe fn report_proc(
        &self,
        hwnd: HWND,
        message: u32,
        wp: usize,
        lp: isize,
    ) -> isize {
        match message {
            WM_COMMAND => match wp & 0xffff {
                COPY => {
                    let body = GetDlgItem(hwnd, BODY as _);
                    SendMessageW(body, EM_SETSEL, 0, -1);
                    SendMessageW(body, WM_COPY, 0, 0);
                    SetFocus(body);
                }
                CLOSE | 2 => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            },
            WM_SIZE => {
                let r = client(hwnd);
                let p = self.px(12);
                let bottom = r.bottom - self.px(46);
                MoveWindow(
                    GetDlgItem(hwnd, BODY as _),
                    p,
                    p,
                    r.right - 2 * p,
                    bottom - 2 * p,
                    1,
                );
                MoveWindow(
                    GetDlgItem(hwnd, COPY as _),
                    r.right - self.px(218),
                    bottom,
                    self.px(102),
                    self.px(34),
                    1,
                );
                MoveWindow(
                    GetDlgItem(hwnd, CLOSE as _),
                    r.right - self.px(104),
                    bottom,
                    self.px(92),
                    self.px(34),
                    1,
                );
                InvalidateRect(hwnd, null(), 1);
            }
            WM_GETMINMAXINFO => {
                let m = &mut *(lp as *mut MINMAXINFO);
                m.ptMinTrackSize.x = self.px(400);
                m.ptMinTrackSize.y = self.px(240);
            }
            WM_ERASEBKGND => {
                FillRect(wp as HDC, &client(hwnd), GetStockObject(WHITE_BRUSH));
                return 1;
            }
            _ => return DefWindowProcW(hwnd, message, wp, lp),
        }
        0
    }
}
