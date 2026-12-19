use super::*;

const fn color(rgb: u32) -> u32 {
    rgb.swap_bytes() >> 8
}
pub(super) const INK: u32 = color(0x172a46);
const MUTED: u32 = color(0x566b83);
const WHITE: u32 = color(0xffffff);
const BLUE: u32 = color(0x185fce);
const AMBER: u32 = color(0xdd8719);
const GREEN: u32 = color(0x139872);
const RED: u32 = color(0xd04148);
const PALE: u32 = color(0xeaf0f7);

#[derive(Default, Clone, Copy)]
pub(super) struct Fonts {
    heading: HFONT,
    bold: HFONT,
    pub(super) body: HFONT,
    pub(super) small: HFONT,
}

impl Fonts {
    pub(super) unsafe fn new(s: &Window) -> Self {
        let make = |height, weight| {
            CreateFontW(
                -s.px(height),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as _,
                0,
                0,
                CLEARTYPE_QUALITY as _,
                0,
                w!("Microsoft YaHei UI"),
            )
        };
        Self {
            heading: make(21, 700),
            bold: make(15, 700),
            body: make(14, 400),
            small: make(13, 400),
        }
    }
    pub(super) unsafe fn release(self) {
        for handle in [self.heading, self.bold, self.body, self.small] {
            if !handle.is_null() {
                DeleteObject(handle);
            }
        }
    }
}

struct Canvas<'a> {
    window: &'a Window,
    dc: HDC,
}

impl Canvas<'_> {
    fn rect(&self, [x, y, w, h]: [i32; 4]) -> RECT {
        RECT {
            left: self.window.px(x),
            top: self.window.px(y),
            right: self.window.px(x + w),
            bottom: self.window.px(y + h),
        }
    }

    unsafe fn fill(&self, bounds: [i32; 4], fill: u32) {
        if bounds[2] <= 0 || bounds[3] <= 0 {
            return;
        }
        SetDCBrushColor(self.dc, fill);
        FillRect(self.dc, &self.rect(bounds), GetStockObject(DC_BRUSH));
    }

    unsafe fn rounded(&self, bounds: [i32; 4], radius: i32, fill: u32, border: u32) {
        let rect = self.rect(bounds);
        SetDCBrushColor(self.dc, fill);
        SetDCPenColor(self.dc, border);
        let brush = SelectObject(self.dc, GetStockObject(DC_BRUSH));
        let pen = SelectObject(self.dc, GetStockObject(DC_PEN));
        let d = self.window.px(radius * 2);
        RoundRect(self.dc, rect.left, rect.top, rect.right, rect.bottom, d, d);
        SelectObject(self.dc, brush);
        SelectObject(self.dc, pen);
    }

    unsafe fn text(&self, bounds: [i32; 4], font: HFONT, color: u32, flags: u32, text: &str) {
        let previous = SelectObject(self.dc, font);
        SetBkMode(self.dc, TRANSPARENT as _);
        SetTextColor(self.dc, color);
        DrawTextW(
            self.dc,
            wide(text).as_ptr(),
            -1,
            &mut self.rect(bounds),
            flags
                | DT_NOPREFIX
                | DT_END_ELLIPSIS
                | if flags & DT_WORDBREAK == 0 {
                    DT_SINGLELINE | DT_VCENTER
                } else {
                    0
                },
        );
        SelectObject(self.dc, previous);
    }

    unsafe fn meters(&self, width: i32, fonts: Fonts) {
        self.text([36, 439, 164, 24], fonts.bold, INK, 0, "六声道实时电平");
        self.text(
            [191, 439, 178, 24],
            fonts.small,
            MUTED,
            0,
            "编码前 PCM  ·  dBFS",
        );
        for (x, tint, label) in [
            (width - 304, GREEN, "RMS"),
            (width - 226, BLUE, "峰值"),
            (width - 148, AMBER, "峰值保持"),
        ] {
            self.fill([x, 450, 14, 3], tint);
            self.text([x + 20, 439, 84, 24], fonts.small, MUTED, 0, label);
        }
        let y = |db: f32| 478 + (-db * 88. / 72.).round() as i32;
        for tick in [0, -18, -36, -54, -72] {
            let line = y(tick as f32);
            self.fill([65, line, width - 101, 1], PALE);
            self.text(
                [28, line - 10, 30, 20],
                fonts.small,
                MUTED,
                DT_RIGHT,
                &tick.to_string(),
            );
        }
        for (i, name) in [
            "左前 FL",
            "右前 FR",
            "中置 C",
            "低音 LFE",
            "左环绕 SL",
            "右环绕 SR",
        ]
        .iter()
        .enumerate()
        {
            let x = 65 + (width - 101) * (2 * i as i32 + 1) / 12;
            let level = self.window.levels.get()[i];
            self.fill([x - 16, 478, 32, 88], PALE);
            let rms = level.current.rms_db;
            for (top, bottom, tint) in [(-12., FLOOR, GREEN), (-6., -12., AMBER), (0., -6., RED)] {
                let begin = y(rms.min(top));
                self.fill([x - 16, begin, 32, y(bottom) - begin], tint);
            }
            if level.hold > FLOOR {
                self.fill([x - 21, y(level.hold) - 1, 42, 2], AMBER);
            }
            if level.current.peak_db > FLOOR {
                self.fill([x - 18, y(level.current.peak_db) - 1, 36, 2], BLUE);
            }
            let reading = if rms <= FLOOR + 0.1 {
                "−∞".into()
            } else {
                format!("{rms:.1}")
            };
            self.text([x - 44, 569, 88, 20], fonts.small, INK, DT_CENTER, &reading);
            self.text([x - 45, 589, 90, 22], fonts.small, MUTED, DT_CENTER, name);
        }
    }

    unsafe fn content(&self, meters_only: bool) {
        let s = self.window;
        let fonts = s.fonts.get();
        let r = client(s.hwnd.get());
        let width = s.dip(r.right);
        let height = s.dip(r.bottom).max(MIN_CONTENT);
        let card = |y, h| self.rounded([18, y, width - 36, h], 10, WHITE, color(0xdce5ef));
        if !meters_only {
            self.fill([0, 0, width + 1, height + 1], color(0xf3f6fb));
        }
        card(430, 188);
        self.meters(width, fonts);
        if meters_only {
            return;
        }
        let view = s.view.borrow();
        if !s.icon.get().is_null() {
            DrawIconEx(
                self.dc,
                s.px(24),
                s.px(16),
                s.icon.get(),
                s.px(42),
                s.px(42),
                0,
                null_mut(),
                DI_NORMAL,
            );
        }
        self.text(
            [79, 8, width - 238, 32],
            fonts.heading,
            INK,
            0,
            concat!(
                "HD820 游戏 5.1 助手  ·  Rust v",
                env!("CARGO_PKG_VERSION_MAJOR"),
                ".",
                env!("CARGO_PKG_VERSION_MINOR"),
                " 预览版"
            ),
        );
        self.text(
            [80, 39, width - 239, 22],
            fonts.small,
            MUTED,
            0,
            "游戏 5.1   →   实时 AC3   →   HD820   →   六路音箱",
        );
        let (label, bg, fg) = match view.phase {
            _ if view.pending_port.is_some() => ("待确认", 0xffefd7, 0x9c5705),
            Phase::Running | Phase::Testing => (view.phase.caption(), 0xd9f6ed, 0x08734e),
            Phase::Waiting | Phase::Starting | Phase::Stopping => {
                (view.phase.caption(), 0xffefd7, 0x9c5705)
            }
            Phase::Error => (view.phase.caption(), 0xffe7e7, 0xae2936),
            _ => (view.phase.caption(), 0xe2e9f2, 0x4c6179),
        };
        self.rounded([width - 136, 20, 112, 32], 16, color(bg), color(bg));
        self.rounded([width - 120, 32, 8, 8], 4, color(fg), color(fg));
        self.text(
            [width - 109, 20, 76, 32],
            fonts.body,
            color(fg),
            DT_CENTER,
            label,
        );
        card(74, 136);
        self.text([36, 84, 100, 27], fonts.bold, INK, 0, "音频链路");
        self.text(
            [148, 84, width - 420, 27],
            fonts.small,
            MUTED,
            0,
            "已用端口自动重连 · 新端口需确认",
        );
        self.text([36, 120, 109, 30], fonts.body, INK, 0, "游戏入口");
        self.text([36, 161, 109, 30], fonts.body, INK, 0, "HD820 输出");
        card(218, 76);
        card(302, 120);
        self.text([36, 310, 103, 24], fonts.bold, INK, 0, "声音调节");
        self.text([36, 343, 105, 28], fonts.body, INK, 0, "游戏音量");
        self.text([36, 378, 105, 28], fonts.body, INK, 0, "补充低音");
        self.text(
            [width - 94, 343, 58, 28],
            fonts.body,
            BLUE,
            DT_RIGHT,
            &format!("{}%", view.volume),
        );
        let bass = if view.bass_enabled {
            format!("{}%", view.bass)
        } else {
            "已关闭".into()
        };
        self.text(
            [width - 94, 378, 58, 28],
            fonts.body,
            if view.bass_enabled { BLUE } else { MUTED },
            DT_RIGHT,
            &bass,
        );
        card(626, height - 642);
        self.text([36, 637, width - 310, 26], fonts.bold, INK, 0, &view.status);
        self.text(
            [width - 297, 637, 261, 26],
            fonts.small,
            MUTED,
            DT_RIGHT,
            "关闭收至托盘 · 右键退出并恢复输出",
        );
        self.text(
            [36, 669, width - 72, 44],
            fonts.small,
            MUTED,
            DT_WORDBREAK,
            &view.detail,
        );
        self.fill([36, 712, width - 72, 1], PALE);
    }
}

impl Window {
    pub(super) unsafe fn paint(&self, target: HDC) {
        let mut clip = RECT::default();
        GetClipBox(target, &mut clip);
        let w = clip.right - clip.left;
        let h = clip.bottom - clip.top;
        if w <= 0 || h <= 0 {
            return;
        }
        let dc = CreateCompatibleDC(target);
        if dc.is_null() {
            return;
        }
        let bitmap = CreateCompatibleBitmap(target, w, h);
        if !bitmap.is_null() {
            let old = SelectObject(dc, bitmap);
            let scroll = self.scroll.get();
            SetViewportOrgEx(dc, -clip.left, -clip.top - scroll, null_mut());
            let only_meters =
                clip.top + scroll >= self.px(430) && clip.bottom + scroll <= self.px(619);
            let canvas = Canvas { window: self, dc };
            if only_meters {
                canvas.fill(
                    [0, 430, self.dip(client(self.hwnd.get()).right) + 1, 189],
                    color(0xf3f6fb),
                );
            }
            canvas.content(only_meters);
            SetViewportOrgEx(dc, 0, 0, null_mut());
            BitBlt(target, clip.left, clip.top, w, h, dc, 0, 0, SRCCOPY);
            SelectObject(dc, old);
            DeleteObject(bitmap);
        }
        DeleteDC(dc);
    }

    pub(super) unsafe fn draw_combo(&self, item: &DRAWITEMSTRUCT) {
        let dc = item.hDC;
        let saved = SaveDC(dc);
        let selected = item.itemState & ODS_SELECTED != 0;
        let list = if item.CtlID == SOURCE as u32 {
            self.sources.borrow()
        } else {
            self.outputs.borrow()
        };
        let mut rect = item.rcItem;
        SetDCBrushColor(dc, if selected { BLUE } else { WHITE });
        FillRect(dc, &rect, GetStockObject(DC_BRUSH));
        if let Some(entry) = list.get(item.itemID as usize) {
            let color = if selected {
                WHITE
            } else if entry.id.is_empty() {
                color(0x97620a)
            } else if item.itemState & ODS_DISABLED != 0 {
                MUTED
            } else {
                INK
            };
            SelectObject(dc, self.fonts.get().body);
            SetBkMode(dc, TRANSPARENT as _);
            SetTextColor(dc, color);
            InflateRect(&mut rect, -self.px(6), 0);
            DrawTextW(
                dc,
                wide(&entry.label).as_ptr(),
                -1,
                &mut rect,
                DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        }
        if item.itemState & ODS_FOCUS != 0 {
            DrawFocusRect(dc, &item.rcItem);
        }
        RestoreDC(dc, saved);
    }

    pub(super) unsafe fn draw_button(&self, item: &DRAWITEMSTRUCT) {
        let (bg, border, fg) = if item.itemState & ODS_DISABLED != 0 {
            (color(0xf0f3f8), color(0xe5eaf2), color(0x8997ab))
        } else if item.itemState & ODS_SELECTED != 0 {
            (color(0x164b9d), color(0x164b9d), WHITE)
        } else if item.CtlID == START as u32 {
            (BLUE, BLUE, WHITE)
        } else {
            (color(0xf6f9ff), color(0xc9d9ef), color(0x24569e))
        };
        let dc = item.hDC;
        let saved = SaveDC(dc);
        let canvas = Canvas { window: self, dc };
        let area = [
            0,
            0,
            self.dip(item.rcItem.right),
            self.dip(item.rcItem.bottom),
        ];
        canvas.fill(area, WHITE);
        canvas.rounded(area, 7, bg, border);
        let mut text = [0; 96];
        let n = GetWindowTextW(item.hwndItem, text.as_mut_ptr(), text.len() as i32);
        canvas.text(
            area,
            self.fonts.get().body,
            fg,
            DT_CENTER,
            &String::from_utf16_lossy(&text[..n as usize]),
        );
        if item.itemState & ODS_FOCUS != 0 {
            let mut focus = item.rcItem;
            InflateRect(&mut focus, -4, -4);
            DrawFocusRect(dc, &focus);
        }
        RestoreDC(dc, saved);
    }
}
