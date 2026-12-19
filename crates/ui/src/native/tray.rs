use super::*;

fn field(dest: &mut [u16], text: &str) {
    let mut offset = 0;
    for c in text.chars() {
        if offset + c.len_utf16() >= dest.len() {
            break;
        }
        offset += c.encode_utf16(&mut dest[offset..]).len();
    }
    dest[offset] = 0;
}

impl Window {
    pub(super) unsafe fn init_icon(&self) {
        let bytes = include_bytes!("../../../../assets/icon.ico");
        let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
        for entry in bytes[6..].as_chunks::<16>().0.iter().take(count) {
            if entry[0] != 32 {
                continue;
            }
            let len = u32::from_le_bytes(entry[8..12].try_into().unwrap());
            let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
            if let Some(data) = bytes.get(offset..offset + len as usize) {
                let icon = CreateIconFromResourceEx(data.as_ptr(), len, 1, 0x30000, 32, 32, 0);
                if !icon.is_null() {
                    self.icon.set(icon);
                    for kind in [ICON_SMALL, ICON_BIG] {
                        SendMessageW(self.hwnd.get(), WM_SETICON, kind as usize, icon as isize);
                    }
                    break;
                }
            }
        }
    }

    unsafe fn tray_data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd.get(),
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: TRAY,
            hIcon: if self.icon.get().is_null() {
                LoadIconW(null_mut(), IDI_APPLICATION)
            } else {
                self.icon.get()
            },
            ..Default::default()
        };
        let v = self.view.borrow();
        let state = if self.quitting.get() {
            "正在退出"
        } else if v.pending_port.is_some() {
            "请确认新端口"
        } else {
            v.phase.caption()
        };
        field(&mut data.szTip, &format!("HD820 游戏 5.1 · {state}"));
        data
    }

    pub(super) unsafe fn add_tray(&self) {
        let data = self.tray_data();
        self.tray_added.set(
            Shell_NotifyIconW(NIM_ADD, &data) != 0 || Shell_NotifyIconW(NIM_MODIFY, &data) != 0,
        );
    }

    pub(super) unsafe fn remove_tray(&self) {
        if self.tray_added.replace(false) {
            Shell_NotifyIconW(NIM_DELETE, &self.tray_data());
        }
    }

    pub(super) unsafe fn update_tray(&self, notify: bool) {
        if !self.tray_added.get() {
            return;
        }
        let mut data = self.tray_data();
        if notify && !self.quitting.get() {
            let v = self.view.borrow();
            let description = if v.pending_port.is_some() {
                Some("检测到新的 USB 数字输出，请打开助手确认端口。")
            } else if v.phase == Phase::Error {
                Some("连接失败，请打开助手查看详情。")
            } else {
                None
            };
            if let Some(text) = description {
                data.uFlags |= NIF_INFO;
                data.dwInfoFlags = NIIF_INFO;
                field(&mut data.szInfoTitle, "HD820 游戏 5.1 助手");
                field(&mut data.szInfo, text);
            }
        }
        Shell_NotifyIconW(NIM_MODIFY, &data);
    }

    pub(super) unsafe fn request_quit(&self) {
        if !self.quitting.replace(true) {
            self.queue(Event::Quit);
            self.update_tray(false);
        }
    }

    pub(super) unsafe fn tray_menu(&self) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let hwnd = self.hwnd.get();
        let v = self.view.borrow();
        let add = |id, label: &str, enabled| {
            AppendMenuW(
                menu,
                if enabled { MF_STRING } else { MF_GRAYED },
                id,
                wide(label).as_ptr(),
            );
        };
        add(OPEN, "打开控制面板", true);
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        add(
            START,
            v.start_label(),
            v.can_start(false) && !self.quitting.get(),
        );
        add(STOP, v.stop_label(), v.can_stop() && !self.quitting.get());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        add(QUIT, "退出并恢复输出", !self.quitting.get());
        drop(v);
        let mut pt = POINT::default();
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let selected = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        if selected != 0 {
            self.command(selected as usize, 0);
        }
    }
}
