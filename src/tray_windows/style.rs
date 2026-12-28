//! Shared Win32 chrome. Keep real EDIT and BUTTON controls for IME, focus,
//! accessibility and selection; paint only the surrounding surfaces and states.
use super::*;
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::UI::Controls::RichEdit::{
    CFM_COLOR, CHARFORMATW, EM_SETBKGNDCOLOR, EM_SETCHARFORMAT, EM_SETPARAFORMAT, EM_SETUNDOLIMIT, MSFTEDIT_CLASS,
    PARAFORMAT, PARAFORMAT2, PFM_SPACEAFTER, SCF_ALL, SCF_DEFAULT, SCF_SELECTION,
};

pub(super) fn paint_message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, s: f32, background: fn(HWND, HDC, f32)) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                background(hwnd, dc, s);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_PRINTCLIENT => {
                background(hwnd, HDC(w.0 as *mut c_void), s);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_DRAWITEM if l.0 != 0 => {
                let item = &*(l.0 as *const DRAWITEMSTRUCT);
                if item.CtlType != ODT_BUTTON { return DefWindowProcW(hwnd, msg, w, l); }
                draw_owner_button(item, s);
                LRESULT(1)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

pub(super) fn control_colors(w: WPARAM, colors: Option<(HBRUSH, COLORREF, COLORREF)>) -> Option<LRESULT> {
    let (brush, fill, text) = colors?;
    if brush.is_invalid() { return None; }
    unsafe {
        let dc = HDC(w.0 as *mut c_void);
        SetTextColor(dc, text);
        SetBkColor(dc, fill);
        let _ = SetBkMode(dc, OPAQUE);
    }
    Some(LRESULT(brush.0 as isize))
}

pub(super) fn dark_caption(hwnd: HWND) {
    // Unsupported attributes on older Windows versions leave the system caption intact.
    unsafe {
        for (attr, value) in [(DWMWA_USE_IMMERSIVE_DARK_MODE, 1u32), (DWMWA_CAPTION_COLOR, workstation_theme().window.0)] {
            let _ = DwmSetWindowAttribute(hwnd, attr, (&value as *const u32).cast(), size_of::<u32>() as u32);
        }
    }
}

pub(super) fn log_body(ui: &Controls, font: HFONT) -> (HWND, bool) {
    // Load the system control once, and keep its class registered while any viewer can exist.
    static RICH_EDIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let available = RICH_EDIT.get_or_init(|| unsafe {
        LoadLibraryExW(w!("Msftedit.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).is_ok()
    });
    let flags = WS_TABSTOP | WS_VSCROLL | WS_HSCROLL | WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL | ES_AUTOHSCROLL) as u32);
    let create = |class| ui.make(class, "", flags, IDC_LOG_EDIT, font, RECT::default());
    if *available {
        let edit = create(MSFTEDIT_CLASS);
        if !edit.is_invalid() {
            let theme = workstation_theme();
            unsafe {
                SendMessageW(edit, EM_SETBKGNDCOLOR, None, Some(LPARAM(theme.field.0 as isize)));
                SendMessageW(edit, EM_SETUNDOLIMIT, None, None);
            }
            text_color(edit, SCF_DEFAULT, theme.text);
            return (edit, true);
        }
    }
    (create(w!("EDIT")), false)
}

fn text_color(edit: HWND, scope: u32, color: COLORREF) {
    let fmt = CHARFORMATW { cbSize: size_of::<CHARFORMATW>() as u32, dwMask: CFM_COLOR, crTextColor: color, ..Default::default() };
    unsafe {
        SendMessageW(edit, EM_SETCHARFORMAT, Some(WPARAM(scope as usize)), Some(LPARAM(&fmt as *const _ as isize)));
    }
}

// Apply formatting to plain Unicode text, never concatenate log content into RTF.
pub(super) fn style_log(edit: HWND, rendered: &str, raw: bool) {
    let t = workstation_theme();
    text_color(edit, SCF_ALL, t.text);
    let spacing = PARAFORMAT2 {
        Base: PARAFORMAT { cbSize: size_of::<PARAFORMAT2>() as u32, dwMask: PFM_SPACEAFTER, ..Default::default() },
        dySpaceAfter: if raw { 30 } else { 100 }, // twips
        ..Default::default()
    };
    unsafe {
        SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
        SendMessageW(edit, EM_SETPARAFORMAT, None, Some(LPARAM(&spacing as *const _ as isize)));
    }
    if raw { return; }
    // Rich Edit indexes UTF-16 code units and stores each CRLF as one paragraph mark.
    let mut start = 0;
    for line in rendered.lines() {
        let end = start + line.encode_utf16().count();
        if line.starts_with('[') && let Some((stamp, body)) = line.split_once("]   ") {
            let cut = start + stamp.encode_utf16().count() + 1;
            unsafe { SendMessageW(edit, EM_SETSEL, Some(WPARAM(start)), Some(LPARAM(cut as isize))); }
            text_color(edit, SCF_SELECTION, t.muted);
            if body.starts_with("[错误]") || body.starts_with("[警告]") {
                unsafe { SendMessageW(edit, EM_SETSEL, Some(WPARAM(cut)), Some(LPARAM(end as isize))); }
                text_color(edit, SCF_SELECTION, t.danger);
            }
        }
        start = end + 1;
    }
}

pub(super) fn rect(x: i32, y: i32, w: i32, h: i32, s: f32) -> RECT {
    RECT { left: px(x, s), top: px(y, s), right: px(x + w, s), bottom: px(y + h, s) }
}

pub(super) fn field_rect(row: usize, s: f32) -> RECT {
    let top = CARD_TOPS[row / 4] + 48 + 42 * (row % 4) as i32;
    rect(136, top, CFG_W - 176, 34, s)
}

pub(super) struct Controls {
    pub hwnd: HWND,
    pub module: HMODULE,
    pub scale: f32,
}

impl Controls {
    pub fn make(&self, class: PCWSTR, text: &str, style: WINDOW_STYLE, id: usize, font: HFONT, rc: RECT) -> HWND {
        unsafe {
            let ctrl = CreateWindowExW(
                WINDOW_EX_STYLE::default(), class, &HSTRING::from(text), WS_CHILD | WS_VISIBLE | style,
                rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top, Some(self.hwnd),
                Some(HMENU(id as *mut c_void)), Some(self.module.into()), None,
            ).unwrap_or_default();
            set_font(ctrl, font);
            if style == BUTTON || style == SWITCH {
                let _ = SetWindowSubclass(ctrl, Some(button_proc), id, self.scale.to_bits() as usize);
            }
            ctrl
        }
    }
}

// Stock objects live for the lifetime of the process. Restore the caller's DC
// (particularly WM_DRAWITEM's font and clip) after every drawing pass.
fn draw(dc: HDC, f: impl FnOnce()) {
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 { return; }
        SelectObject(dc, GetStockObject(DC_BRUSH));
        SelectObject(dc, GetStockObject(DC_PEN));
        f();
        let _ = RestoreDC(dc, saved);
    }
}

fn surface(dc: HDC, r: RECT, fill: COLORREF, border: COLORREF, radius: i32) {
    unsafe {
        SetDCBrushColor(dc, fill);
        SetDCPenColor(dc, border);
        let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, radius * 2, radius * 2);
    }
}

fn button_text(dc: HDC, hwnd: HWND, mut rc: RECT, color: COLORREF, align: DRAW_TEXT_FORMAT) {
    unsafe {
        let font = SendMessageW(hwnd, WM_GETFONT, None, None);
        SelectObject(dc, HGDIOBJ(font.0 as *mut c_void));
        let _ = SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, color);
        let mut text: Vec<_> = get_text(hwnd).encode_utf16().collect();
        DrawTextW(dc, &mut text, &mut rc, align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
    }
}

pub(super) fn draw_owner_button(item: &DRAWITEMSTRUCT, s: f32) {
    let t = workstation_theme();
    let id = item.CtlID as usize;
    let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
    let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
    let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
    let hot = HOT_BUTTON.get() == item.hwndItem;
    let primary = id == IDC_SAVE;
    let base = if id >= IDC_LOG_RAW { t.panel } else { t.window };
    let (fill, text) = if disabled {
        (t.panel, t.muted)
    } else if primary {
        (if pressed { rgb((97, 130, 226)) } else if hot { rgb((152, 178, 255)) } else { t.accent }, t.window)
    } else {
        let bg = if pressed { t.field } else if hot { rgb((39, 51, 68)) } else { t.panel };
        (bg, if hot && id == IDC_LOG_CLEAR { t.danger } else { t.text })
    };
    let edge = if focused { if primary { t.text } else { t.accent } }
        else if primary { fill } else if hot { t.muted } else { t.border };
    let dc = item.hDC;
    draw(dc, || {
        surface(dc, item.rcItem, base, base, 0);
        surface(dc, item.rcItem, fill, edge, px(7, s));
        button_text(dc, item.hwndItem, item.rcItem, text, DT_CENTER);
    });
}

fn paint_switch(hwnd: HWND, dc: HDC, s: f32) {
    let mut rc = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_err() { return; }
    let t = workstation_theme();
    let checked = is_checked(hwnd);
    let focused = unsafe { GetFocus() } == hwnd;
    let hot = HOT_BUTTON.get() == hwnd;
    let base = if unsafe { GetDlgCtrlID(hwnd) } as usize == IDC_SHOW_KEY { t.window } else { t.panel };
    draw(dc, || {
        surface(dc, rc, base, base, 0);
        let bg = if hot { rgb((32, 43, 59)) } else { base };
        surface(dc, rc, bg, if focused { t.accent } else { bg }, px(6, s));
        let mut track = rect(6, 0, 30, 18, s);
        track.top = (rc.bottom - px(18, s)) / 2;
        track.bottom = track.top + px(18, s);
        let track_color = if checked { t.accent } else { rgb((71, 84, 102)) };
        surface(dc, track, track_color, track_color, px(9, s));
        let d = px(3, s);
        let size = track.bottom - track.top - 2 * d;
        let x = if checked { track.right - size - d } else { track.left + d };
        let knob = RECT { left: x, right: x + size, top: track.top + d, bottom: track.bottom - d };
        let ink = if checked { t.window } else { t.text };
        surface(dc, knob, ink, ink, size / 2);
        rc.left = track.right + px(8, s);
        button_text(dc, hwnd, rc, t.text, DT_LEFT);
    });
}

// Subclass only the painting of checkbox switches: BS_AUTOCHECKBOX still
// owns the checked state, space-bar behavior and accessibility semantics.
unsafe extern "system" fn button_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, id: usize, data: usize) -> LRESULT {
    let switch = matches!(id, IDC_SHOW_KEY | IDC_LOG_RAW | IDC_LOG_AUTO);
    unsafe {
        match msg {
            WM_MOUSEMOVE if HOT_BUTTON.get() != hwnd => {
                let mut tracking = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, ..Default::default() };
                if TrackMouseEvent(&mut tracking).is_ok() {
                    HOT_BUTTON.set(hwnd);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            WM_MOUSELEAVE | WM_NCDESTROY if HOT_BUTTON.get() == hwnd => {
                HOT_BUTTON.set(HWND::default());
                if msg != WM_NCDESTROY { let _ = InvalidateRect(Some(hwnd), None, false); }
            }
            WM_ERASEBKGND if switch => return LRESULT(1),
            WM_PAINT if switch => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                paint_switch(hwnd, dc, f32::from_bits(data as u32));
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            WM_PRINTCLIENT if switch => {
                paint_switch(hwnd, HDC(w.0 as *mut c_void), f32::from_bits(data as u32));
                return LRESULT(0);
            }
            _ => {}
        }
        let result = DefSubclassProc(hwnd, msg, w, l);
        if switch && matches!(msg, BM_SETCHECK | BM_SETSTATE | WM_SETFOCUS | WM_KILLFOCUS) {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        result
    }
}

pub(super) fn paint_config_background(hwnd: HWND, dc: HDC, s: f32) {
    let t = workstation_theme();
    let focus = unsafe { GetFocus() };
    let mut client = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() { return; }
    draw(dc, || {
        surface(dc, client, t.window, t.window, 0);
        for y in CARD_TOPS {
            surface(dc, rect(20, y, CFG_W - 40, CARD_H, s), t.panel, t.border, px(12, s));
        }
        for (row, id) in FIELD_IDS.iter().enumerate() {
            let active = unsafe { GetDlgItem(Some(hwnd), *id as i32) }.ok() == Some(focus);
            surface(dc, field_rect(row, s), t.field, if active { t.accent } else { t.border }, px(6, s));
        }
    });
}

pub(super) fn paint_log_background(hwnd: HWND, dc: HDC, s: f32) {
    let t = workstation_theme();
    let mut client = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() { return; }
    let pad = px(20, s);
    let panel = RECT { left: pad, top: px(LOG_PANEL_Y, s), right: client.right - pad, bottom: client.bottom - pad };
    draw(dc, || {
        surface(dc, client, t.window, t.window, 0);
        surface(dc, panel, t.panel, t.border, px(12, s));
        let body = RECT { top: px(LOG_BODY_Y, s), ..panel };
        surface(dc, body, t.field, t.border, px(12, s));
        // Square join between the toolbar and log, keeping the lower corners rounded.
        let strip = RECT { left: body.left + 1, top: body.top, right: body.right - 1, bottom: body.top + px(12, s) };
        surface(dc, strip, t.field, t.field, 0);
        surface(dc, RECT { bottom: strip.top + 1, ..strip }, t.border, t.border, 0);
    });
}
