//! Native Win32 windows opened from the system tray menu:
//! 1. Model / API endpoint / API key configuration dialog with live hot-reload.
//! 2. Live run log viewer with Chinese summary formatting, raw JSON toggle, and auto-tail.
use crate::agent::Ev;
use crate::config::{ApiConfigEdit, Config};
use crate::floating_ui::Event;
use serde_json::Value;
use std::cell::RefCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass, ShellExecuteW};
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, EM_GETFIRSTVISIBLELINE, EM_GETSEL, EM_LINESCROLL, EM_SCROLLCARET, EM_SETLIMITTEXT,
    EM_SETPASSWORDCHAR, EM_SETSEL, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED, ODT_BUTTON, SetWindowTheme, WM_MOUSELEAVE,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

const CFG_CLASS: PCWSTR = w!("fish-skydive config window");
const LOG_CLASS: PCWSTR = w!("fish-skydive log window");
const UI_FONT_FAMILY: PCWSTR = w!("Microsoft YaHei UI");
const MONO_FONT_FAMILY: PCWSTR = w!("Consolas");

const BST_CHECKED: usize = 1;
const BST_UNCHECKED: usize = 0;

// SS_CENTERIMAGE | SS_NOPREFIX | SS_ENDELLIPSIS: single line, literal '&' in paths and names.
const LABEL: WINDOW_STYLE = WINDOW_STYLE(0x0200 | 0x0080 | 0x4000);
const LABEL_RIGHT: WINDOW_STYLE = WINDOW_STYLE(LABEL.0 | 2);
const BUTTON: WINDOW_STYLE = WINDOW_STYLE(WS_TABSTOP.0 | BS_OWNERDRAW as u32);
const SWITCH: WINDOW_STYLE = WINDOW_STYLE(WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32);
const CFG_W: i32 = 648;
const CFG_H: i32 = 592;
const CARD_TOPS: [i32; 2] = [64, 302];
const CARD_H: i32 = 226;
const LOG_MIN_W: i32 = 600;
const LOG_MIN_H: i32 = 292;
const LOG_PANEL_Y: i32 = 84;
const LOG_BODY_Y: i32 = LOG_PANEL_Y + 56;
const IDC_TITLE: usize = 90;
const IDC_SECTION: usize = 91;
const IDC_PROVIDER: usize = 92;
const IDC_TRANSCRIBER: usize = 93;
const IDC_LOG_STATE: usize = 94;

// Config dialog control IDs
const IDC_MODEL: usize = 101;
const IDC_URL: usize = 102;
const IDC_KEY_ENV: usize = 103;
const IDC_API_KEY: usize = 104;
const IDC_SHOW_KEY: usize = 105;
const IDC_TR_MODEL: usize = 106;
const IDC_TR_URL: usize = 107;
const IDC_TR_KEY_ENV: usize = 108;
const IDC_TR_API_KEY: usize = 109;
const IDC_STATUS: usize = 110;
const IDC_OPEN_TOML: usize = 111;
const IDC_SAVE: usize = 112;
const IDC_CLOSE: usize = 113;
const FIELD_IDS: [usize; 8] = [IDC_MODEL, IDC_URL, IDC_KEY_ENV, IDC_API_KEY, IDC_TR_MODEL, IDC_TR_URL, IDC_TR_KEY_ENV, IDC_TR_API_KEY];

// Log viewer control IDs
const IDC_LOG_FILE: usize = 201;
const IDC_LOG_RAW: usize = 202;
const IDC_LOG_AUTO: usize = 203;
const IDC_LOG_REFRESH: usize = 204;
const IDC_LOG_CLEAR: usize = 205;
const IDC_LOG_FOLDER: usize = 206;
const IDC_LOG_EDIT: usize = 207;
const LOG_TIMER: usize = 201;
const MAX_LOG_LINES: usize = 500;

/// Runtime file paths passed into the UI thread so tray dialogs edit the exact active config and tail the active log.
#[derive(Clone, Default)]
pub struct UiContext {
    pub settings_path: PathBuf,
    pub env_path: PathBuf,
    pub log_dir: PathBuf,
    pub log: Option<crate::log::Log>,
}

struct ConfigWindowState {
    hwnd: HWND,
    scale: f32,
    font: HFONT,
    title_font: HFONT,
    section_font: HFONT,
    bg_brush: HBRUSH,
    panel_brush: HBRUSH,
    field_brush: HBRUSH,
    ctx: UiContext,
    events: UnboundedSender<Ev>,
    provider_name: String,
    transcribe_section: String,
    model: HWND,
    url: HWND,
    key_env: HWND,
    api_key: HWND,
    show_key: HWND,
    tr_model: HWND,
    tr_url: HWND,
    tr_key_env: HWND,
    tr_api_key: HWND,
    status: HWND,
    status_color: COLORREF,
}

struct LogWindowState {
    hwnd: HWND,
    ui_font: HFONT,
    title_font: HFONT,
    mono_font: HFONT,
    bg_brush: HBRUSH,
    edit_bg_brush: HBRUSH,
    scale: f32,
    ctx: UiContext,
    title: HWND,
    live: HWND,
    file_label: HWND,
    raw_chk: HWND,
    auto_chk: HWND,
    refresh_btn: HWND,
    clear_btn: HWND,
    folder_btn: HWND,
    edit: HWND,
    rich: bool,
    active_file: Option<PathBuf>,
    last_len: u64,
    last_modified: Option<std::time::SystemTime>,
    clear_offset: usize,
    raw_mode: bool,
    auto_scroll: bool,
}

thread_local! {
    static CFG_WIN: RefCell<Option<ConfigWindowState>> = const { RefCell::new(None) };
    static LOG_WIN: RefCell<Option<LogWindowState>> = const { RefCell::new(None) };
    static HOT_BUTTON: std::cell::Cell<HWND> = const { std::cell::Cell::new(HWND(std::ptr::null_mut())) };
}

fn px(dip: i32, scale: f32) -> i32 {
    (dip as f32 * scale).round() as i32
}

const fn rgb(c: (u8, u8, u8)) -> COLORREF {
    COLORREF(c.0 as u32 | ((c.1 as u32) << 8) | ((c.2 as u32) << 16))
}

#[derive(Clone, Copy)]
struct WorkstationTheme {
    window: COLORREF,
    panel: COLORREF,
    field: COLORREF,
    border: COLORREF,
    text: COLORREF,
    muted: COLORREF,
    accent: COLORREF,
    success: COLORREF,
    danger: COLORREF,
}

const fn workstation_theme() -> WorkstationTheme {
    WorkstationTheme {
        window: rgb((11, 15, 20)),
        panel: rgb((19, 26, 34)),
        field: rgb((15, 20, 27)),
        border: rgb((44, 56, 72)),
        text: rgb((231, 237, 245)),
        muted: rgb((139, 154, 175)),
        accent: rgb((124, 156, 255)),
        success: rgb((69, 212, 131)),
        danger: rgb((255, 107, 122)),
    }
}

fn create_font(family: PCWSTR, dip: i32, scale: f32, bold: bool) -> HFONT {
    unsafe {
        CreateFontW(
            -px(dip, scale).max(11),
            0,
            0,
            0,
            if bold { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            family,
        )
    }
}

fn set_font(hwnd: HWND, font: HFONT) {
    if !hwnd.is_invalid() && !font.is_invalid() {
        unsafe {
            SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        }
    }
}

mod style;
use style::*;

fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let written = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..written])
    }
}

fn set_text(hwnd: HWND, text: &str) {
    let wide = HSTRING::from(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, &wide);
    }
}

fn is_checked(hwnd: HWND) -> bool {
    unsafe { SendMessageW(hwnd, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize == BST_CHECKED }
}

fn set_checked(hwnd: HWND, checked: bool) {
    unsafe {
        SendMessageW(
            hwnd,
            BM_SETCHECK,
            Some(WPARAM(if checked { BST_CHECKED } else { BST_UNCHECKED })),
            Some(LPARAM(0)),
        );
    }
}

fn apply_icon(hwnd: HWND, icon: HICON) {
    if !icon.is_invalid() {
        unsafe {
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(icon.0 as isize)));
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(icon.0 as isize)));
        }
    }
}

fn focus_existing(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn work_area() -> RECT {
    unsafe {
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST), &mut info).as_bool() {
            info.rcWork
        } else {
            RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }
        }
    }
}

fn center_rect(area: RECT, w: i32, h: i32) -> (i32, i32) {
    (area.left + (area.right - area.left - w).max(0) / 2, area.top + (area.bottom - area.top - h).max(0) / 2)
}

fn register_window_class(module: HMODULE, name: PCWSTR, proc: WNDPROC) -> bool {
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: module.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            // Both windows paint their complete client area. Avoid a light flash on resize.
            hbrBackground: HBRUSH::default(),
            lpszClassName: name,
            ..Default::default()
        };
        RegisterClassW(&wc) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS
    }
}

/// Forward keyboard navigation (`Tab`, `Enter`, `Esc`) to open tray dialogs from the UI message loop.
pub fn handle_dialog_message(msg: &mut MSG) -> bool {
    let cfg = CFG_WIN.with_borrow(|s| s.as_ref().map(|w| w.hwnd));
    let log = LOG_WIN.with_borrow(|s| s.as_ref().map(|w| w.hwnd));
    for hwnd in [cfg, log].into_iter().flatten() {
        if msg.hwnd != hwnd && !unsafe { IsChild(hwnd, msg.hwnd).as_bool() } {
            continue;
        }
        if msg.message == WM_KEYDOWN {
            match msg.wParam.0 {
                0x1B => unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    return true;
                },
                0x0D => unsafe {
                    // Owner-drawn buttons aren't reported as default push buttons by Win32.
                    match GetDlgCtrlID(msg.hwnd) as usize {
                        IDC_SHOW_KEY | IDC_OPEN_TOML | IDC_SAVE | IDC_CLOSE | IDC_LOG_RAW | IDC_LOG_AUTO
                        | IDC_LOG_REFRESH | IDC_LOG_CLEAR | IDC_LOG_FOLDER => {
                            SendMessageW(msg.hwnd, BM_CLICK, None, None);
                        }
                        _ if Some(hwnd) == cfg => on_config_save(hwnd),
                        _ => return false,
                    }
                    return true;
                },
                _ => {}
            }
        }
        return unsafe { IsDialogMessageW(hwnd, msg).as_bool() };
    }
    false
}

/// Destroy any open tray dialogs when `fish-skydive` exits.
pub fn close_all() {
    if let Some(hwnd) = CFG_WIN.with_borrow(|s| s.as_ref().map(|w| w.hwnd)) {
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
    if let Some(hwnd) = LOG_WIN.with_borrow(|s| s.as_ref().map(|w| w.hwnd)) {
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

// ============================================================================
// 1. Model / API Endpoint / API Key Configuration Window
// ============================================================================

pub fn open_config_window(ctx: UiContext, events: UnboundedSender<Ev>, icon: HICON, scale: f32) {
    if let Some(existing) = CFG_WIN.with_borrow(|s| s.as_ref().map(|w| w.hwnd))
        && unsafe { IsWindow(Some(existing)).as_bool() }
    {
        refresh_config_fields();
        focus_existing(existing);
        return;
    }

    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else { return };
    if !register_window_class(module, CFG_CLASS, Some(config_wnd_proc)) {
        return;
    }

    let edit = Config::read_api_edit(&ctx.settings_path, &ctx.env_path).unwrap_or_default();
    let area = work_area();
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
    let mut frame = RECT::default();
    unsafe {
        let _ = AdjustWindowRectEx(&mut frame, style, false, WS_EX_CONTROLPARENT);
    }
    let frame_w = frame.right - frame.left;
    let frame_h = frame.bottom - frame.top;
    let scale = scale.min((area.right - area.left - frame_w) as f32 / CFG_W as f32)
        .min((area.bottom - area.top - frame_h) as f32 / CFG_H as f32).max(0.75);
    let win_w = px(CFG_W, scale) + frame_w;
    let win_h = px(CFG_H, scale) + frame_h;
    let (wx, wy) = center_rect(area, win_w, win_h);

    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            WS_EX_CONTROLPARENT,
            CFG_CLASS,
            w!("fish-skydive  /  设置"),
            style,
            wx,
            wy,
            win_w,
            win_h,
            None,
            None,
            Some(module.into()),
            None,
        )
    }) else {
        return;
    };
    apply_icon(hwnd, icon);
    dark_caption(hwnd);
    let theme = workstation_theme();
    let font = create_font(UI_FONT_FAMILY, 14, scale, false);
    let title_font = create_font(UI_FONT_FAMILY, 22, scale, true);
    let section_font = create_font(UI_FONT_FAMILY, 16, scale, true);
    let bg_brush = unsafe { CreateSolidBrush(theme.window) };
    let panel_brush = unsafe { CreateSolidBrush(theme.panel) };
    let field_brush = unsafe { CreateSolidBrush(theme.field) };

    let ui = Controls { hwnd, module, scale };
    let at = |x, y, w, h| rect(x, y, w, h, scale);
    ui.make(w!("STATIC"), "API 配置", LABEL, IDC_TITLE, title_font, at(22, 12, 340, 40));
    let show_key = ui.make(w!("BUTTON"), "显示全部密钥", SWITCH, IDC_SHOW_KEY, font, at(492, 15, 136, 34));
    for (y, text, id, name) in [
        (CARD_TOPS[0], "主模型", IDC_PROVIDER, &edit.provider_name),
        (CARD_TOPS[1], "语音转写", IDC_TRANSCRIBER, &edit.transcribe_section),
    ] {
        ui.make(w!("STATIC"), text, LABEL, IDC_SECTION, section_font, at(40, y + 10, 124, 30));
        ui.make(w!("STATIC"), name, LABEL_RIGHT, id, font, at(180, y + 10, 428, 30));
    }
    let values = [&edit.model, &edit.url, &edit.key_env, &edit.api_key, &edit.transcribe_model,
        &edit.transcribe_url, &edit.transcribe_key_env, &edit.transcribe_api_key];
    let [model, url, key_env, api_key, tr_model, tr_url, tr_key_env, tr_api_key] = std::array::from_fn(|row| {
        let mut r = field_rect(row, scale);
        let label = ["模型名称", "API 地址", "密钥变量", "API 密钥"][row % 4];
        ui.make(w!("STATIC"), label, LABEL, 0, font, RECT { left: px(40, scale), right: px(128, scale), ..r });
        let mut style = WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        if row % 4 == 3 { style |= WINDOW_STYLE(ES_PASSWORD as u32); }
        r.left += px(10, scale);
        r.right -= px(10, scale);
        r.top += px(7, scale);
        r.bottom -= px(4, scale);
        ui.make(w!("EDIT"), values[row], style, FIELD_IDS[row], font, r)
    });
    let status = ui.make(w!("STATIC"), "保存后自动重新加载配置", LABEL, IDC_STATUS, font, at(22, 542, 276, 36));
    ui.make(w!("BUTTON"), "打开配置", BUTTON, IDC_OPEN_TOML, font, at(324, 542, 96, 36));
    ui.make(w!("BUTTON"), "关闭", BUTTON, IDC_CLOSE, font, at(428, 542, 76, 36));
    ui.make(w!("BUTTON"), "保存并生效", BUTTON, IDC_SAVE, font, at(512, 542, 116, 36));

    CFG_WIN.with(|slot| {
        *slot.borrow_mut() = Some(ConfigWindowState {
            hwnd,
            scale,
            font,
            title_font,
            section_font,
            bg_brush,
            panel_brush,
            field_brush,
            ctx,
            events,
            provider_name: edit.provider_name,
            transcribe_section: edit.transcribe_section,
            model,
            url,
            key_env,
            api_key,
            show_key,
            tr_model,
            tr_url,
            tr_key_env,
            tr_api_key,
            status,
            status_color: theme.muted,
        });
    });

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(model));
    }
}

fn refresh_config_fields() {
    let meta = CFG_WIN.with_borrow(|slot| {
        let w = slot.as_ref()?;
        Some((w.ctx.settings_path.clone(), w.ctx.env_path.clone()))
    });
    let Some((settings_path, env_path)) = meta else { return };
    let Ok(edit) = Config::read_api_edit(&settings_path, &env_path) else { return };
    let handles = CFG_WIN.with(|slot| {
        let mut slot = slot.borrow_mut();
        let w = slot.as_mut()?;
        w.provider_name = edit.provider_name.clone();
        w.transcribe_section = edit.transcribe_section.clone();
        Some((w.hwnd, w.show_key, w.model, w.url, w.key_env, w.api_key, w.tr_model, w.tr_url, w.tr_key_env, w.tr_api_key))
    });
    // Call SetWindowTextW AFTER releasing CFG_WIN borrow so synchronous WM_CTLCOLOR* callbacks never re-enter RefCell.
    if let Some((hwnd, show, model, url, key_env, api_key, tr_model, tr_url, tr_key_env, tr_api_key)) = handles {
        if is_checked(show) {
            unsafe { SendMessageW(show, BM_CLICK, None, None); }
        }
        for (id, name) in [(IDC_PROVIDER, &edit.provider_name), (IDC_TRANSCRIBER, &edit.transcribe_section)] {
            if let Ok(label) = unsafe { GetDlgItem(Some(hwnd), id as i32) } { set_text(label, name); }
        }
        set_text(model, &edit.model);
        set_text(url, &edit.url);
        set_text(key_env, &edit.key_env);
        set_text(api_key, &edit.api_key);
        set_text(tr_model, &edit.transcribe_model);
        set_text(tr_url, &edit.transcribe_url);
        set_text(tr_key_env, &edit.transcribe_key_env);
        set_text(tr_api_key, &edit.transcribe_api_key);
        config_status("保存后自动重新加载配置", workstation_theme().muted);
    }
}

fn config_status(text: &str, color: COLORREF) {
    let status = CFG_WIN.with_borrow_mut(|state| {
        let st = state.as_mut()?;
        st.status_color = color;
        Some(st.status)
    });
    if let Some(status) = status { set_text(status, text); }
}

fn on_config_save(hwnd: HWND) {
    let payload = CFG_WIN.with_borrow(|slot| {
        let w = slot.as_ref()?;
        let edit = ApiConfigEdit {
            provider_name: w.provider_name.clone(),
            model: get_text(w.model),
            url: get_text(w.url),
            key_env: get_text(w.key_env),
            api_key: get_text(w.api_key),
            transcribe_section: w.transcribe_section.clone(),
            transcribe_model: get_text(w.tr_model),
            transcribe_url: get_text(w.tr_url),
            transcribe_key_env: get_text(w.tr_key_env),
            transcribe_api_key: get_text(w.tr_api_key),
        };
        Some((w.ctx.clone(), w.events.clone(), edit))
    });
    let Some((ctx, events, edit)) = payload else { return };

    match Config::save_api_edit(&ctx.settings_path, &ctx.env_path, &edit) {
        Ok(cfg) => {
            if events.send(Ev::Floating(Event::ReloadConfig)).is_ok() {
                config_status(&format!("已保存：{}", cfg.provider.model), workstation_theme().success);
            } else {
                config_status("已保存，请重启以应用配置", workstation_theme().danger);
            }
        }
        Err(e) => {
            let msg = format!("{e:#}");
            config_status(&format!("保存失败：{msg}"), workstation_theme().danger);
            let title = HSTRING::from("配置校验失败");
            let body = HSTRING::from(&msg);
            unsafe {
                let _ = MessageBoxW(Some(hwnd), &body, &title, MB_OK | MB_ICONWARNING);
            }
        }
    }
}

extern "system" fn config_wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| config_wnd_proc_inner(hwnd, msg, w, l)))
        .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, w, l) })
}

fn config_wnd_proc_inner(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = w.0 & 0xffff;
            if FIELD_IDS.contains(&id) {
                match (w.0 >> 16) as u32 {
                    EN_SETFOCUS | EN_KILLFOCUS => unsafe { let _ = InvalidateRect(Some(hwnd), None, false); },
                    EN_CHANGE => config_status("有未保存的修改", workstation_theme().muted),
                    _ => {}
                }
                return LRESULT(0);
            }
            match id {
                IDC_SHOW_KEY => {
                    let ctrls = CFG_WIN.with_borrow(|slot| slot.as_ref().map(|st| (st.show_key, st.api_key, st.tr_api_key)));
                    if let Some((show_key, api_key, tr_api_key)) = ctrls {
                        let show = is_checked(show_key);
                        let ch = if show { 0usize } else { '●' as usize };
                        unsafe {
                            SendMessageW(api_key, EM_SETPASSWORDCHAR, Some(WPARAM(ch)), Some(LPARAM(0)));
                            SendMessageW(tr_api_key, EM_SETPASSWORDCHAR, Some(WPARAM(ch)), Some(LPARAM(0)));
                            let _ = InvalidateRect(Some(api_key), None, true);
                            let _ = InvalidateRect(Some(tr_api_key), None, true);
                        }
                    }
                }
                IDC_SAVE | 1 /* IDOK */ => on_config_save(hwnd),
                IDC_OPEN_TOML => {
                    if let Some(path) = CFG_WIN.with_borrow(|slot| slot.as_ref().map(|s| s.ctx.settings_path.clone())) {
                        let target = HSTRING::from(path.as_os_str());
                        unsafe {
                            ShellExecuteW(Some(hwnd), w!("open"), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                        }
                    }
                }
                IDC_CLOSE | 2 /* IDCANCEL */ => unsafe {
                    let _ = DestroyWindow(hwnd);
                },
                _ => {}
            }
            LRESULT(0)
        }
        WM_PAINT | WM_PRINTCLIENT | WM_DRAWITEM | WM_ERASEBKGND => {
            let s = CFG_WIN.with_borrow(|state| state.as_ref().map_or(1.0, |st| st.scale));
            paint_message(hwnd, msg, w, l, s, paint_config_background)
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let id = unsafe { GetDlgCtrlID(HWND(l.0 as *mut c_void)) } as usize;
            let t = workstation_theme();
            let colors = CFG_WIN.with_borrow(|state| {
                let st = state.as_ref()?;
                Some(match id {
                    IDC_TITLE | IDC_SHOW_KEY => (st.bg_brush, t.window, t.text),
                    IDC_STATUS => (st.bg_brush, t.window, st.status_color),
                    IDC_SECTION => (st.panel_brush, t.panel, t.text),
                    _ if msg == WM_CTLCOLOREDIT => (st.field_brush, t.field, t.text),
                    _ => (st.panel_brush, t.panel, t.muted),
                })
            });
            control_colors(w, colors).unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, w, l) })
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            CFG_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().take() {
                    unsafe {
                        if !st.font.is_invalid() {
                            let _ = DeleteObject(st.font.into());
                        }
                        if !st.title_font.is_invalid() {
                            let _ = DeleteObject(st.title_font.into());
                        }
                        if !st.section_font.is_invalid() {
                            let _ = DeleteObject(st.section_font.into());
                        }
                        if !st.bg_brush.is_invalid() {
                            let _ = DeleteObject(st.bg_brush.into());
                        }
                        if !st.panel_brush.is_invalid() {
                            let _ = DeleteObject(st.panel_brush.into());
                        }
                        if !st.field_brush.is_invalid() {
                            let _ = DeleteObject(st.field_brush.into());
                        }
                    }
                }
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

// ============================================================================
// 2. Live Run Log Viewer Window
// ============================================================================

pub fn open_log_window(ctx: UiContext, icon: HICON, scale: f32) {
    if let Some(existing) = LOG_WIN.with_borrow(|s| s.as_ref().map(|w| w.hwnd))
        && unsafe { IsWindow(Some(existing)).as_bool() }
    {
        refresh_log_view(true);
        focus_existing(existing);
        return;
    }

    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else { return };
    if !register_window_class(module, LOG_CLASS, Some(log_wnd_proc)) {
        return;
    }

    let area = work_area();
    let scale = scale.min((area.right - area.left) as f32 / LOG_MIN_W as f32);
    let win_w = px(900, scale).min(area.right - area.left);
    let win_h = px(620, scale).min(area.bottom - area.top);
    let (wx, wy) = center_rect(area, win_w, win_h);
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            WS_EX_CONTROLPARENT,
            LOG_CLASS,
            w!("fish-skydive  /  日志"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            wx,
            wy,
            win_w,
            win_h,
            None,
            None,
            Some(module.into()),
            None,
        )
    }) else {
        return;
    };
    apply_icon(hwnd, icon);

    dark_caption(hwnd);
    let ui_font = create_font(UI_FONT_FAMILY, 14, scale, false);
    let title_font = create_font(UI_FONT_FAMILY, 22, scale, true);
    let mono_font = create_font(MONO_FONT_FAMILY, 15, scale, false);
    let theme = workstation_theme();
    let bg_brush = unsafe { CreateSolidBrush(theme.window) };
    let edit_bg_brush = unsafe { CreateSolidBrush(theme.field) };

    let ui = Controls { hwnd, module, scale };
    let mk = |class, text: &str, style, id, font| ui.make(class, text, style, id, font, RECT::default());
    let title = mk(w!("STATIC"), "运行日志", LABEL, IDC_TITLE, title_font);
    let live = mk(w!("STATIC"), "等待日志", LABEL_RIGHT, IDC_LOG_STATE, ui_font);
    let file_label = mk(w!("STATIC"), "", LABEL, IDC_LOG_FILE, ui_font);
    let raw_chk = mk(w!("BUTTON"), "原始 JSON", SWITCH, IDC_LOG_RAW, ui_font);
    let auto_chk = mk(w!("BUTTON"), "自动滚动", SWITCH, IDC_LOG_AUTO, ui_font);
    set_checked(auto_chk, true);
    let refresh_btn = mk(w!("BUTTON"), "刷新", BUTTON, IDC_LOG_REFRESH, ui_font);
    let clear_btn = mk(w!("BUTTON"), "清空视图", BUTTON, IDC_LOG_CLEAR, ui_font);
    let folder_btn = mk(w!("BUTTON"), "打开目录", BUTTON, IDC_LOG_FOLDER, ui_font);
    let (edit, rich) = log_body(&ui, mono_font);
    unsafe {
        let _ = SetWindowTheme(edit, w!("DarkMode_Explorer"), PCWSTR::null());
        SendMessageW(edit, EM_SETLIMITTEXT, Some(WPARAM(0x7FFF_FFFF)), Some(LPARAM(0)));
        let _ = SetTimer(Some(hwnd), LOG_TIMER, 500, None);
    }

    LOG_WIN.with(|slot| {
        *slot.borrow_mut() = Some(LogWindowState {
            hwnd,
            ui_font,
            title_font,
            mono_font,
            bg_brush,
            edit_bg_brush,
            scale,
            ctx,
            title,
            live,
            file_label,
            raw_chk,
            auto_chk,
            refresh_btn,
            clear_btn,
            folder_btn,
            edit,
            rich,
            active_file: None,
            last_len: u64::MAX,
            last_modified: None,
            clear_offset: 0,
            raw_mode: false,
            auto_scroll: true,
        });
    });

    layout_log_window(hwnd);
    refresh_log_view(true);

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn layout_log_window(hwnd: HWND) {
    let mut rc = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_err() {
        return;
    }
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);
    let ctrls = LOG_WIN.with_borrow(|slot| {
        let st = slot.as_ref()?;
        Some((st.scale, st.title, st.live, st.file_label, st.raw_chk, st.auto_chk, st.refresh_btn, st.clear_btn, st.folder_btn, st.edit))
    });
    let Some((s, title, live, file_label, raw_chk, auto_chk, refresh_btn, clear_btn, folder_btn, edit)) = ctrls else { return };
    let p = |n| px(n, s);
    let y = p(LOG_PANEL_Y + 12);
    let body = p(LOG_BODY_Y + 16);
    unsafe {
        let _ = MoveWindow(title, p(22), p(12), p(210), p(34), true);
        let _ = MoveWindow(live, w - p(184), p(15), p(160), p(28), true);
        let _ = MoveWindow(file_label, p(23), p(46), (w - p(46)).max(1), p(24), true);
        let _ = MoveWindow(raw_chk, p(32), y, p(124), p(32), true);
        let _ = MoveWindow(auto_chk, p(164), y, p(110), p(32), true);
        let _ = MoveWindow(refresh_btn, w - p(288), y, p(64), p(32), true);
        let _ = MoveWindow(clear_btn, w - p(216), y, p(88), p(32), true);
        let _ = MoveWindow(folder_btn, w - p(120), y, p(88), p(32), true);
        let _ = MoveWindow(edit, p(36), body, (w - p(68)).max(1), (h - body - p(32)).max(1), true);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn resolve_log_file(ctx: &UiContext) -> Option<PathBuf> {
    if let Some(log) = &ctx.log {
        // Rotation leaves the old file in place. Follow the writer, not a startup path.
        let path = log.path();
        return path.is_file().then_some(path);
    }
    let entries = std::fs::read_dir(&ctx.log_dir).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
            && best.as_ref().is_none_or(|(t, _)| modified > *t)
        {
            best = Some((modified, path));
        }
    }
    best.map(|(_, p)| p)
}

fn refresh_log_view(force: bool) {
    // Snapshot state and release RefCell borrow BEFORE doing any I/O or Win32 SetWindowTextW/SendMessageW
    // (SetWindowTextW synchronously fires WM_CTLCOLORSTATIC on this same thread!).
    let snap = LOG_WIN.with_borrow(|slot| {
        let st = slot.as_ref()?;
        Some((
            st.ctx.clone(),
            st.active_file.clone(),
            st.last_len,
            st.last_modified,
            st.clear_offset,
            st.raw_mode,
            st.auto_scroll,
            st.live,
            st.file_label,
            st.edit,
            st.rich,
        ))
    });
    let Some((ctx, prev_file, prev_len, prev_modified, prev_clear, raw_mode, auto_scroll, live, file_label, edit, rich)) = snap else {
        return;
    };

    let Some(path) = resolve_log_file(&ctx) else {
        if force || prev_file.is_some() {
            LOG_WIN.with_borrow_mut(|state| {
                if let Some(st) = state { st.active_file = None; }
            });
            set_text(live, "等待日志");
            set_text(file_label, &ctx.log_dir.to_string_lossy());
            set_text(edit, "暂无运行日志。开始任务后，新记录会显示在这里。");
        }
        return;
    };

    let switched = prev_file.as_ref() != Some(&path);
    let Ok(info) = std::fs::metadata(&path) else { return };
    let file_len = info.len();
    let modified = info.modified().ok();
    if !force && !switched && file_len == prev_len && modified == prev_modified {
        return;
    }

    let replaced = switched || file_len < prev_len || (file_len == prev_len && modified != prev_modified);
    let clear_offset = if replaced { 0 } else { prev_clear };
    let Ok(bytes) = std::fs::read(&path) else {
        LOG_WIN.with_borrow_mut(|state| {
            if let Some(st) = state { st.active_file = None; }
        });
        set_text(live, "读取失败");
        set_text(file_label, &path.to_string_lossy());
        set_text(edit, "无法读取日志文件。请检查文件权限，或稍后刷新。");
        return;
    };
    let start = clear_offset.min(bytes.len());
    let slice = String::from_utf8_lossy(&bytes[start..]);
    let rendered = render_log_lines(&slice, raw_mode, MAX_LOG_LINES);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("run.jsonl");
    let header_text = format!("{name}     {:.1} KB", file_len as f64 / 1024.0);

    LOG_WIN.with(|slot| {
        if let Some(st) = slot.borrow_mut().as_mut() {
            st.active_file = Some(path);
            st.last_len = file_len;
            st.last_modified = modified;
            st.clear_offset = clear_offset;
        }
    });

    // Borrow is completely released here — safe against re-entrant WM_CTLCOLORSTATIC!
    if switched || force { set_text(live, "●  实时更新"); }
    set_text(file_label, &header_text);
    unsafe {
        let mut from = 0u32;
        let mut to = 0u32;
        let keep_position = !auto_scroll && !replaced;
        let first = if keep_position {
            SendMessageW(edit, EM_GETSEL, Some(WPARAM(&mut from as *mut _ as usize)), Some(LPARAM(&mut to as *mut _ as isize)));
            SendMessageW(edit, EM_GETFIRSTVISIBLELINE, None, None).0
        } else { 0 };
        SendMessageW(edit, WM_SETREDRAW, Some(WPARAM(0)), None);
        set_text(edit, &rendered);
        if rich { style_log(edit, &rendered, raw_mode); }
        if auto_scroll {
            // Keep the start of long JSON rows in view, rather than the last column.
            SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(0)));
            SendMessageW(edit, WM_VSCROLL, Some(WPARAM(SB_BOTTOM.0 as usize)), None);
            SendMessageW(edit, WM_HSCROLL, Some(WPARAM(SB_LEFT.0 as usize)), None);
        } else if keep_position {
            SendMessageW(edit, EM_SETSEL, Some(WPARAM(from as usize)), Some(LPARAM(to as isize)));
            let current = SendMessageW(edit, EM_GETFIRSTVISIBLELINE, None, None).0;
            SendMessageW(edit, EM_LINESCROLL, None, Some(LPARAM(first - current)));
        } else {
            SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(0)));
            SendMessageW(edit, EM_SCROLLCARET, None, None);
        }
        SendMessageW(edit, WM_SETREDRAW, Some(WPARAM(1)), None);
        let _ = InvalidateRect(Some(edit), None, false);
    }
}

/// Render JSONL lines into either human-readable Chinese summaries or raw JSON lines.
pub(crate) fn render_log_lines(content: &str, raw_mode: bool, max_lines: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    // Stop parsing once the visible tail is full, even for multi-megabyte files.
    for line in content.lines().rev() {
        if lines.len() == max_lines { break; }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if raw_mode {
            lines.push(trimmed.to_string());
        } else if let Some(formatted) = format_log_line(trimmed) {
            lines.push(formatted);
        }
    }
    if lines.is_empty() {
        return "（当前视图暂无新日志）".into();
    }
    lines.reverse();
    lines.join("\r\n")
}

/// Convert a single JSONL event into a concise human-readable line; returns `None` for noisy takeover events.
pub(crate) fn format_log_line(line: &str) -> Option<String> {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Some(line.to_string());
    };
    let ev = v["ev"].as_str().unwrap_or("event");
    if ev == "takeover" {
        return None;
    }
    let ms = v["t"].as_u64().unwrap_or(0);
    let ts = format!("{:02}:{:02}.{}", ms / 60_000, (ms % 60_000) / 1000, (ms % 1000) / 100);
    let body = match ev {
        "start" => format!(
            "启动 fish-skydive    模型：{}    执行：{}",
            v["model"].as_str().unwrap_or("-"),
            if v["execute"].as_bool().unwrap_or(false) { "开启" } else { "关闭" }
        ),
        "session_open" => "会话已就绪".into(),
        "said" => {
            if let Some(s) = v["text"].as_str() {
                format!("收到指令：{s}")
            } else {
                format!("收到指令（{} 字）", v["text"]["chars"].as_u64().unwrap_or(0))
            }
        }
        "ask" => format!(
            "请求模型 {} [{}/{}帧 {}p, {}]",
            v["model"].as_str().unwrap_or("-"),
            v["route"].as_str().unwrap_or("-"),
            v["stream"].as_str().unwrap_or("I"),
            v["height"].as_u64().unwrap_or(0),
            v["why"].as_str().unwrap_or("-")
        ),
        "ask_failed" => format!(
            "[错误] 请求失败 ({}ms)：{}",
            v["ms"].as_u64().unwrap_or(0),
            v["error"].as_str().unwrap_or("-")
        ),
        "written_down" => format!(
            "语音转写成功 ({}ms, {})",
            v["ms"].as_u64().unwrap_or(0),
            v["by"].as_str().unwrap_or("-")
        ),
        "not_written_down" => format!(
            "[错误] 语音转写失败 ({})：{}",
            v["by"].as_str().unwrap_or("-"),
            v["error"].as_str().unwrap_or("-")
        ),
        "config_reloaded" => format!(
            "配置已热重载 | 主模型={} | 接口={} | 语音={}",
            v["model"].as_str().unwrap_or("-"),
            v["url"].as_str().unwrap_or("-"),
            v["transcribe_model"].as_str().unwrap_or("-")
        ),
        "config_reload_failed" => format!("[错误] 配置热重载失败：{}", v["error"].as_str().unwrap_or("-")),
        "local_open" | "local_url" => format!("打开：{}", v["label"].as_str().unwrap_or("-")),
        "local_multi_open" => format!("并行启动：{} 个应用", v["count"].as_u64().unwrap_or(0)),
        "delegate" => format!(
            "派发子模型 [{}] → {}",
            v["role"].as_str().unwrap_or("子任务"),
            v["model"].as_str().unwrap_or("-")
        ),
        "work_done" => format!(
            "{} [{} / {}] ({}ms)",
            if v["ok"].as_bool().unwrap_or(false) { "子模型完成" } else { "[错误] 子模型失败" },
            v["role"].as_str().unwrap_or("子任务"),
            v["model"].as_str().unwrap_or("-"),
            v["ms"].as_u64().unwrap_or(0)
        ),
        "bg_windows_start" => {
            let models: Vec<&str> = v["models"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            format!(
                "已提交 {} 项窗口任务 / 模型 [{}]",
                v["count"].as_u64().unwrap_or(0),
                if models.is_empty() { "-".into() } else { models.join(", ") }
            )
        }
        "bg_worker_start" => format!("任务 #{}：启动线程 {} → 进程 {}，本批运行 {} 个", v["item"], v["thread"], v["pid"], v["active"]),
        "bg_worker_bound" => format!("任务 #{} 已绑定窗口，光标 {}，本批活动光标 {} 个", v["item"], v["cursor"], v["active_cursors"]),
        "bg_worker_done" => format!("任务 #{}：{}（{}ms）", v["item"], v["reason"].as_str().unwrap_or("-"), v["ms"]),
        "bg_windows_done" if v["peak_workers"].is_number() => format!(
            "窗口任务结束：成功 {} / 未完成 {} · 并发峰值 {} 进程 / {} 光标",
            v["succeeded"], v["failed"], v["peak_workers"], v["peak_cursors"]
        ),
        "bg_windows_done" => format!("窗口任务结束：{} 项，{}", v["count"], if v["ok"] == true { "成功" } else { "未完成" }),
        "task_end" => format!(
            "任务结束（{}，共 {} 步）",
            v["why"].as_str().unwrap_or("完成"),
            v["steps"].as_u64().unwrap_or(0)
        ),
        "exit" => format!("程序退出（本次费用 ${:.4}）", v["usd"].as_f64().unwrap_or(0.0)),
        other => format!("{other}  {v}"),
    };
    Some(format!("[{ts}]   {body}"))
}

extern "system" fn log_wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| log_wnd_proc_inner(hwnd, msg, w, l)))
        .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, w, l) })
}

fn log_wnd_proc_inner(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_GETMINMAXINFO if l.0 != 0 => {
            let scale = LOG_WIN.with_borrow(|state| state.as_ref().map_or(1.0, |st| st.scale));
            let info = unsafe { &mut *(l.0 as *mut MINMAXINFO) };
            info.ptMinTrackSize = POINT { x: px(LOG_MIN_W, scale), y: px(LOG_MIN_H, scale) };
            LRESULT(0)
        }
        WM_SIZE => {
            if w.0 != SIZE_MINIMIZED as usize { layout_log_window(hwnd); }
            LRESULT(0)
        }
        WM_TIMER if w.0 == LOG_TIMER => {
            refresh_log_view(false);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = w.0 & 0xffff;
            match id {
                IDC_LOG_RAW => {
                    let raw_chk = LOG_WIN.with_borrow(|slot| slot.as_ref().map(|st| st.raw_chk));
                    if let Some(chk) = raw_chk {
                        let checked = is_checked(chk);
                        LOG_WIN.with(|slot| {
                            if let Some(st) = slot.borrow_mut().as_mut() {
                                st.raw_mode = checked;
                            }
                        });
                        refresh_log_view(true);
                    }
                }
                IDC_LOG_AUTO => {
                    let auto_chk = LOG_WIN.with_borrow(|slot| slot.as_ref().map(|st| st.auto_chk));
                    if let Some(chk) = auto_chk {
                        let checked = is_checked(chk);
                        LOG_WIN.with(|slot| {
                            if let Some(st) = slot.borrow_mut().as_mut() {
                                st.auto_scroll = checked;
                            }
                        });
                        if checked { refresh_log_view(true); }
                    }
                }
                IDC_LOG_REFRESH => refresh_log_view(true),
                IDC_LOG_CLEAR => {
                    let edit = LOG_WIN.with(|slot| {
                        let mut slot = slot.borrow_mut();
                        let st = slot.as_mut()?;
                        let len = st
                            .active_file
                            .as_ref()
                            .and_then(|p| std::fs::metadata(p).ok())
                            .map(|m| m.len() as usize)
                            .unwrap_or(0);
                        st.clear_offset = len;
                        Some(st.edit)
                    });
                    if let Some(edit) = edit {
                        set_text(edit, "（已清空当前视图，新产生的日志将继续显示）");
                    }
                }
                IDC_LOG_FOLDER => {
                    if let Some(dir) = LOG_WIN.with_borrow(|slot| slot.as_ref().map(|s| s.ctx.log_dir.clone())) {
                        let _ = std::fs::create_dir_all(&dir);
                        let target = HSTRING::from(Path::new(&dir).as_os_str());
                        unsafe {
                            ShellExecuteW(Some(hwnd), w!("open"), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                        }
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_PAINT | WM_PRINTCLIENT | WM_DRAWITEM | WM_ERASEBKGND => {
            let s = LOG_WIN.with_borrow(|state| state.as_ref().map_or(1.0, |st| st.scale));
            paint_message(hwnd, msg, w, l, s, paint_log_background)
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let ctrl = HWND(l.0 as *mut c_void);
            let t = workstation_theme();
            let colors = LOG_WIN.with_borrow(|state| {
                let st = state.as_ref()?;
                if ctrl == st.edit { return Some((st.edit_bg_brush, t.field, t.text)); }
                let color = if ctrl == st.live && st.active_file.is_some() { t.success }
                    else if ctrl == st.file_label || ctrl == st.live { t.muted } else { t.text };
                Some((st.bg_brush, t.window, color))
            });
            control_colors(w, colors).unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, w, l) })
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), LOG_TIMER);
            }
            LOG_WIN.with(|slot| {
                if let Some(st) = slot.borrow_mut().take() {
                    unsafe {
                        if !st.ui_font.is_invalid() {
                            let _ = DeleteObject(st.ui_font.into());
                        }
                        if !st.title_font.is_invalid() {
                            let _ = DeleteObject(st.title_font.into());
                        }
                        if !st.mono_font.is_invalid() {
                            let _ = DeleteObject(st.mono_font.into());
                        }
                        if !st.bg_brush.is_invalid() {
                            let _ = DeleteObject(st.bg_brush.into());
                        }
                        if !st.edit_bg_brush.is_invalid() {
                            let _ = DeleteObject(st.edit_bg_brush.into());
                        }
                    }
                }
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_jsonl_events_and_filters_takeover_in_summary_mode() {
        let sample = concat!(
            r#"{"ev":"start","t":120,"model":"auto/deepseek-v4.1-flash","execute":true}"#, "\n",
            r#"{"ev":"takeover","t":500,"what":"Key"}"#, "\n",
            r#"{"ev":"ask","t":2117,"model":"auto/deepseek-v4.1-flash","route":"fast-reflex","stream":"I","height":540,"why":"speech"}"#, "\n",
            r#"{"ev":"ask_failed","t":2151,"ms":31,"error":"HTTP 429 quota"}"#, "\n",
            r#"{"ev":"config_reloaded","t":4000,"model":"auto/deepseek-v4.1-flash","url":"http://127.0.0.1:3425/v1","transcribe_model":"workbuddy/workbuddy-transcribe"}"#, "\n",
        );
        let summary = render_log_lines(sample, false, 100);
        assert!(summary.contains("启动 fish-skydive") && summary.contains("auto/deepseek-v4.1-flash"));
        assert!(!summary.contains("takeover"), "summary mode should filter noisy takeover rows");
        assert!(summary.contains("请求失败 (31ms)"));
        assert!(summary.contains("配置已热重载"));

        let raw = render_log_lines(sample, true, 100);
        assert!(raw.contains(r#""ev":"takeover""#), "raw mode should preserve all JSONL lines");
        let tail = render_log_lines(sample, false, 2);
        assert_eq!(tail.lines().count(), 2);
        assert!(tail.lines().next().unwrap().contains("请求失败"));
        assert!(tail.lines().last().unwrap().contains("配置已热重载"));
    }

    #[test]
    fn workstation_theme_keeps_graphite_surface_and_blue_accent() {
        let theme = workstation_theme();

        assert_eq!(theme.window, rgb((11, 15, 20)));
        assert_eq!(theme.panel, rgb((19, 26, 34)));
        assert_eq!(theme.field, rgb((15, 20, 27)));
        assert_eq!(theme.text, rgb((231, 237, 245)));
        assert_eq!(theme.muted, rgb((139, 154, 175)));
        assert_eq!(theme.accent, rgb((124, 156, 255)));
    }

    #[test]
    fn viewer_follows_the_current_run_when_the_file_rotates() {
        let dir = std::env::temp_dir().join(format!("tray-rotate-{}", std::process::id()));
        let log = crate::log::Log::start(&crate::config::Log {
            dir: dir.to_string_lossy().into_owned(), max_total_mb: 1, keep_days: 0, text: false,
        }).unwrap();
        let ctx = UiContext { log_dir: dir.clone(), log: Some(log.clone()), ..Default::default() };
        let first = log.path();
        log.ev("start", serde_json::json!({"data": "x".repeat(256 * 1024)}));
        log.ev("session_open", serde_json::json!({}));
        let next = log.path();
        assert_ne!(first, next);
        assert!(first.exists());
        let current = resolve_log_file(&ctx);
        drop((ctx, log));
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(current.as_ref(), Some(&next));
    }

    // Optional visual evidence from the isolated fixture only, never the user's desktop.
    fn preview(hwnd: HWND, name: &str) {
        if let Some(dir) = std::env::var_os("TRAY_TEST_PREVIEWS") {
            unsafe { let _ = UpdateWindow(hwnd); }
            let frame = crate::windows_ctl::capture_window(hwnd).expect("render test window");
            frame.save(&PathBuf::from(dir).join(name)).unwrap();
        }
    }

    #[test]
    fn config_and_log_windows_open_save_and_tail_on_private_desktop() {
        use windows::Win32::System::StationsAndDesktops::*;
        std::thread::spawn(|| unsafe {
            let desktop = CreateDesktopW(
                w!("fish-skydive-tray-dialogs-test"),
                None,
                None,
                DESKTOP_CONTROL_FLAGS(0),
                GENERIC_ALL.0,
                None,
            )
            .unwrap();
            SetThreadDesktop(desktop).unwrap();

            let dir = std::env::temp_dir().join(format!("fish-skydive-tray-dlg-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let log_dir = dir.join("logs");
            std::fs::create_dir_all(&log_dir).unwrap();
            let settings_path = dir.join("settings.toml");
            let env_path = dir.join(".env");
            let log_file = log_dir.join("run-20261227-023900-1.jsonl");
            std::fs::write(
                &settings_path,
                "[model]\r\nprovider = \"workbuddy\"\r\n[provider.workbuddy]\r\napi = \"deepseek\"\r\nmodel = \"old/model\"\r\nurl = \"http://127.0.0.1:3425/v1\"\r\nkey_env = \"TRAY_DLG_TEST_KEY\"\r\ntranscribe = \"openai\"\r\n[transcribe.openai]\r\nmodel = \"workbuddy/workbuddy-transcribe\"\r\nurl = \"http://127.0.0.1:3425/v1\"\r\nkey_env = \"TRAY_DLG_TEST_KEY\"\r\n",
            )
            .unwrap();
            std::fs::write(&env_path, "TRAY_DLG_TEST_KEY=initial-secret\r\n").unwrap();
            std::fs::write(
                &log_file,
                "{\"ev\":\"start\",\"t\":10,\"model\":\"old/model\",\"execute\":true}\n{\"ev\":\"ask_failed\",\"t\":42,\"ms\":20,\"error\":\"HTTP 429 quota\"}\n",
            )
            .unwrap();

            let ctx = UiContext {
                settings_path: settings_path.clone(),
                env_path: env_path.clone(),
                log_dir,
                log: None,
            };
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

            open_config_window(ctx.clone(), tx, HICON::default(), 1.0);
            let (cfg_hwnd, model_hwnd, key_hwnd) = CFG_WIN.with_borrow(|s| {
                let st = s.as_ref().expect("config window should open");
                assert_eq!(get_text(st.model), "old/model");
                assert_eq!(get_text(st.api_key), "initial-secret");
                (st.hwnd, st.model, st.api_key)
            });
            set_text(model_hwnd, "auto/deepseek-v4.1-flash");
            preview(cfg_hwnd, "api.png");
            let show = GetDlgItem(Some(cfg_hwnd), IDC_SHOW_KEY as i32).unwrap();
            let speech_key = GetDlgItem(Some(cfg_hwnd), IDC_TR_API_KEY as i32).unwrap();
            for visible in [true, false] {
                SendMessageW(show, BM_CLICK, None, None);
                for key in [key_hwnd, speech_key] {
                    assert_eq!(SendMessageW(key, windows::Win32::UI::Controls::EM_GETPASSWORDCHAR, None, None).0 == 0, visible);
                }
            }
            set_text(key_hwnd, "updated-secret-777");
            let mut enter = MSG { hwnd: model_hwnd, message: WM_KEYDOWN, wParam: WPARAM(13), ..Default::default() };
            assert!(handle_dialog_message(&mut enter));
            assert!(matches!(rx.try_recv(), Ok(Ev::Floating(Event::ReloadConfig))));
            assert_eq!(Config::load(&settings_path, None, None).unwrap().provider.model, "auto/deepseek-v4.1-flash");
            assert_eq!(crate::key::Key::read_raw("TRAY_DLG_TEST_KEY", &env_path).as_deref(), Some("updated-secret-777"));
            let saved = std::fs::read_to_string(&settings_path).unwrap();
            std::fs::write(&settings_path, saved.replace("workbuddy", "secondary")).unwrap();
            refresh_config_fields();
            assert_eq!(get_text(GetDlgItem(Some(cfg_hwnd), IDC_PROVIDER as i32).unwrap()), "secondary");

            open_log_window(ctx, HICON::default(), 1.0);
            let log_text = LOG_WIN.with_borrow(|s| {
                let st = s.as_ref().expect("log window should open");
                get_text(st.edit)
            });
            assert!(log_text.contains("启动 fish-skydive") && log_text.contains("HTTP 429 quota"), "{log_text}");

            let (log_hwnd, raw, auto, edit) = LOG_WIN.with_borrow(|s| {
                let st = s.as_ref().unwrap();
                (st.hwnd, st.raw_chk, st.auto_chk, st.edit)
            });
            let sample = std::fs::read_to_string(&log_file).unwrap();
            std::fs::write(&log_file, sample.replace("429", "503")).unwrap();
            let file = std::fs::File::options().write(true).open(&log_file).unwrap();
            file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(1)).unwrap();
            drop(file);
            refresh_log_view(false);
            let updated = get_text(edit).contains("503");
            std::fs::write(&log_file, concat!(
                "{\"ev\":\"start\",\"t\":0,\"model\":\"auto/deepseek-v4.1-flash\",\"execute\":true}\n",
                "{\"ev\":\"session_open\",\"t\":215}\n",
                "{\"ev\":\"said\",\"t\":1412,\"text\":\"整理今天的会议记录\"}\n",
                "{\"ev\":\"ask\",\"t\":1523,\"model\":\"deepseek-flash\",\"route\":\"fast\",\"height\":720,\"why\":\"speech\"}\n",
                "{\"ev\":\"delegate\",\"t\":2841,\"role\":\"文档整理\",\"model\":\"deepseek-flash\"}\n",
                "{\"ev\":\"work_done\",\"t\":7232,\"role\":\"文档整理\",\"model\":\"deepseek-flash\",\"ok\":true,\"ms\":4391}\n",
                "{\"ev\":\"task_end\",\"t\":7421,\"steps\":4}\n"
            )).unwrap();
            refresh_log_view(true);
            let displayed = get_text(edit);
            assert_eq!(displayed.lines().count(), 7, "{displayed:?}");
            assert!(displayed.ends_with("共 4 步）"), "{displayed:?}");
            preview(log_hwnd, "log.png");
            if std::env::var_os("TRAY_TEST_PREVIEWS").is_some() {
                let frame = crate::windows_ctl::capture_window(edit).unwrap();
                frame.save(&PathBuf::from(std::env::var_os("TRAY_TEST_PREVIEWS").unwrap()).join("body.png")).unwrap();
                let distinct = frame.bgra.chunks_exact(4).any(|p| p[..3] == [175, 154, 139]);
                assert!(distinct, "timestamps should be visually distinct from the event text");
            }
            SendMessageW(raw, BM_CLICK, None, None);
            assert!(get_text(edit).contains(r#""ev":"ask""#));
            let _ = SetFocus(Some(raw));
            let mut tab = MSG { hwnd: raw, message: WM_KEYDOWN, wParam: WPARAM(9), ..Default::default() };
            let navigated = handle_dialog_message(&mut tab) && windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() == auto;
            let mut limits = MINMAXINFO::default();
            SendMessageW(log_hwnd, WM_GETMINMAXINFO, None, Some(LPARAM(&mut limits as *mut _ as isize)));
            let width = limits.ptMinTrackSize.x;
            let _ = MoveWindow(log_hwnd, 0, 0, width.max(380), 370, true);
            let mut previous = RECT::default();
            for id in [IDC_LOG_RAW, IDC_LOG_AUTO, IDC_LOG_REFRESH, IDC_LOG_CLEAR, IDC_LOG_FOLDER] {
                let mut control = RECT::default();
                GetWindowRect(GetDlgItem(Some(log_hwnd), id as i32).unwrap(), &mut control).unwrap();
                assert!(control.left >= previous.right || control.top >= previous.bottom, "toolbar overlaps at {width}: {id}");
                previous = control;
            }
            assert!(navigated, "Tab should reach the next log control");
            assert!(updated, "same-size replacement should be visible");
            assert_eq!(GetWindowLongPtrW(model_hwnd, GWL_EXSTYLE) & WS_EX_CLIENTEDGE.0 as isize, 0, "no sunken system border");

            preview(log_hwnd, "narrow.png");
            SendMessageW(auto, BM_CLICK, None, None);
            assert!(!is_checked(auto));
            let replacement = "{\"ev\":\"session_open\",\"t\":215}\n".repeat(80);
            std::fs::write(&log_file, &replacement).unwrap();
            refresh_log_view(true);
            SendMessageW(edit, EM_SETSEL, Some(WPARAM(3)), Some(LPARAM(8)));
            SendMessageW(edit, EM_LINESCROLL, None, Some(LPARAM(10)));
            let first = SendMessageW(edit, EM_GETFIRSTVISIBLELINE, None, None);
            assert!(first.0 > 0);
            std::fs::write(&log_file, format!("{replacement}last row\n")).unwrap();
            refresh_log_view(false);
            assert_eq!(SendMessageW(edit, EM_GETFIRSTVISIBLELINE, None, None), first);
            assert_eq!(SendMessageW(edit, EM_GETSEL, None, None).0, (8 << 16) | 3);
            SendMessageW(log_hwnd, WM_COMMAND, Some(WPARAM(IDC_LOG_CLEAR)), None);
            std::fs::write(&log_file, format!("{replacement}last row\nnew row\n")).unwrap();
            refresh_log_view(false);
            assert_eq!(get_text(edit), "new row");
            assert!(std::fs::read_to_string(&log_file).unwrap().starts_with(&replacement));

            close_all();
            assert!(CFG_WIN.with_borrow(|s| s.is_none()));
            assert!(LOG_WIN.with_borrow(|s| s.is_none()));

            std::env::remove_var("TRAY_DLG_TEST_KEY");
            let _ = std::fs::remove_dir_all(&dir);
        })
        .join()
        .unwrap();
    }
}
