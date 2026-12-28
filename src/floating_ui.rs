//! A compact, topmost anti-aliased floating input pill with auto-wrapping and a tray icon.
use anyhow::{Context, Result, bail};
use crate::agent::Ev;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    EM_GETFIRSTVISIBLELINE, EM_GETLINECOUNT, EM_LINESCROLL, EM_REPLACESEL, EM_SCROLLCARET, EM_SETMARGINS, EM_SETRECTNP,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::Ime::{GCS_COMPSTR, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_RETURN, VK_SHIFT,
};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};
use windows_numerics::Vector2;

const PILL_WIDTH: i32 = 240;
const PILL_HEIGHT: i32 = 36;
const TOP_GAP: i32 = 18;
const PREVIEW_OFFSET: i32 = PILL_WIDTH + 12;
const PAD_LEFT: i32 = 16;
const MIC_CENTER_RIGHT: i32 = 18;
const CANCEL_GAP: i32 = 24;
const EDIT_RIGHT_IDLE: i32 = 36;
const EDIT_RIGHT_BUSY: i32 = 60;
const BTN_HIT_RADIUS: i32 = 15;
const FONT_SIZE_DIP: i32 = 14;
const MAX_VISIBLE_LINES: i32 = 6;
const DRAG_THRESHOLD: i32 = 3;

const TIMER: usize = 1;
const TRAY_ID: u32 = 1;
const WM_TRAY: u32 = WM_APP + 1;
const WM_WAKE: u32 = WM_APP + 2;
pub const WM_SHOW_PILL: u32 = WM_APP + 3;
const WM_MOUSELEAVE: u32 = 0x02A3;
const ID_INPUT: usize = 1;
const ID_MIC: usize = 2;
const ID_CANCEL: usize = 3;
const MENU_SHOW: usize = 20;
const MENU_EXIT: usize = 21;
const MENU_CONFIG: usize = 22;
const MENU_LOG: usize = 23;

const DEFAULT_PLACEHOLDER: &str = "输入任务或说话";
const FONT_FAMILY: PCWSTR = w!("Microsoft YaHei UI");

// The pill and its native EDIT child deliberately share this opaque inner color.  A
// transparent EDIT background would expose a rectangular patch over the layered pill.
const PILL_BG_RGB: (u8, u8, u8) = (24, 35, 50); // #182332
const TEXT_RGB: (u8, u8, u8) = (242, 246, 252); // #F2F6FC
const PLACEHOLDER_RGB: (u8, u8, u8) = (185, 199, 219); // #B9C7DB
const PLACEHOLDER_REC_RGB: (u8, u8, u8) = (255, 142, 152); // #FF8E98
const ICON_IDLE_RGB: (u8, u8, u8) = (135, 150, 172); // #8796AC
const ICON_HOVER_RGB: (u8, u8, u8) = (242, 246, 252);
const ICON_DISABLED_RGB: (u8, u8, u8) = (96, 110, 132);
const ICON_REC_RGB: (u8, u8, u8) = (255, 142, 152); // #FF8E98
const ICON_ALWAYS_RGB: (u8, u8, u8) = (56, 189, 248); // #38BDF8

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MicMode {
    Toggle,
    Always,
    Unavailable,
}

pub enum Event {
    Submit(String),
    ToggleMic,
    Cancel,
    ReloadConfig,
    Exit,
}

enum Command {
    State { text: String, recording: bool, busy: bool },
    MicMode(MicMode),
    Quit,
}

#[derive(Clone)]
pub struct Handle {
    tx: Sender<Command>,
    hwnd: Arc<AtomicUsize>,
}

impl Handle {
    fn new(tx: Sender<Command>, hwnd: Arc<AtomicUsize>) -> Self {
        Self { tx, hwnd }
    }

    fn wake(&self) {
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut c_void)), WM_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn set_state(&self, text: String, recording: bool, busy: bool) {
        if self.tx.send(Command::State { text, recording, busy }).is_err() {
            eprintln!("无法将悬浮窗状态发送给窗口线程");
            return;
        }
        self.wake();
    }

    pub fn set_mic_mode(&self, mode: MicMode) {
        if self.tx.send(Command::MicMode(mode)).is_ok() {
            self.wake();
        }
    }

    fn quit(&self) {
        let _ = self.tx.send(Command::Quit);
        self.wake();
    }
}

pub struct Window {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Window {
    pub fn start(events: UnboundedSender<Ev>, mic: MicMode, ctx: crate::tray_windows::UiContext) -> Result<Self> {
        Self::start_with_mode(events, mic, false, ctx)
    }

    fn start_preview(events: UnboundedSender<Ev>) -> Result<Self> {
        Self::start_with_mode(events, MicMode::Toggle, true, crate::tray_windows::UiContext::default())
    }

    fn start_with_mode(
        events: UnboundedSender<Ev>,
        mic: MicMode,
        preview: bool,
        ctx: crate::tray_windows::UiContext,
    ) -> Result<Self> {
        let (commands, command_rx) = channel();
        let (ready_tx, ready_rx) = channel();
        let hwnd_slot = Arc::new(AtomicUsize::new(0));
        let thread_hwnd = hwnd_slot.clone();
        let thread = thread::spawn(move || run_ui(events, command_rx, ready_tx, thread_hwnd, mic, preview, ctx));
        match ready_rx.recv().context("悬浮窗线程退出")? {
            Ok(()) => Ok(Self { handle: Handle::new(commands, hwnd_slot), thread: Some(thread) }),
            Err(e) => {
                if let Err(panic) = thread.join() {
                    eprintln!("悬浮窗线程异常退出：{panic:?}");
                }
                Err(e)
            }
        }
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }
}

pub async fn preview() -> Result<()> {
    let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let window = Window::start_preview(events)?;
    let handle = window.handle();
    let mut preview = Preview::default();
    preview.start(&handle);
    while let Some(event) = rx.recv().await {
        if let Ev::Floating(event) = event {
            if !preview.handle_event(&handle, event) {
                break;
            }
        }
    }
    drop(window);
    Ok(())
}

#[derive(Default)]
struct Preview {
    recording: bool,
    busy: bool,
}

impl Preview {
    fn start(&self, handle: &Handle) {
        handle.set_state("预览 · 输入任务后按 Enter".into(), self.recording, self.busy);
    }

    fn handle_event(&mut self, handle: &Handle, event: Event) -> bool {
        match event {
            Event::Submit(text) => {
                let sample = text.lines().next().unwrap_or("").chars().take(8).collect::<String>();
                let suffix = if text.chars().count() > 8 { "…" } else { "" };
                self.busy = true;
                handle.set_state(format!("预览已提交：{sample}{suffix}"), self.recording, self.busy);
            }
            Event::ToggleMic => {
                self.recording = !self.recording;
                self.busy = self.recording;
                handle.set_state(
                    if self.recording { "预览 · 模拟录音中" } else { "预览 · 模拟录音已停止" }.into(),
                    self.recording,
                    self.busy,
                );
            }
            Event::Cancel => {
                (self.recording, self.busy) = (false, false);
                handle.set_state("预览 · 已取消".into(), self.recording, self.busy);
            }
            Event::ReloadConfig => {}
            Event::Exit => return false,
        }
        true
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.handle.quit();
        if let Some(thread) = self.thread.take() {
            if let Err(panic) = thread.join() {
                eprintln!("悬浮窗线程异常退出：{panic:?}");
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HitTarget {
    None,
    Mic,
    Cancel,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PillLayout {
    pill_w: i32,
    pill_h: i32,
    edit_x: i32,
    edit_y: i32,
    edit_w: i32,
    edit_h: i32,
    visible_lines: i32,
}

#[derive(Clone, Copy, Debug)]
struct RenderSpec {
    width: i32,
    height: i32,
    scale: f32,
    mic_mode: MicMode,
    recording: bool,
    show_cancel: bool,
    hover: HitTarget,
    pressed: HitTarget,
}

/// 32-bit top-down premultiplied BGRA surface used by Direct2D and `UpdateLayeredWindow`.
struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    #[cfg(test)]
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Dib {
    fn new(w: i32, h: i32) -> Result<Self> {
        let head = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(None);
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(
                Some(dc),
                &BITMAPINFO { bmiHeader: head, ..Default::default() },
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )?;
            SelectObject(dc, bitmap.into());
            Ok(Self {
                dc,
                bitmap,
                #[cfg(test)]
                bits: bits.cast(),
                w,
                h,
            })
        }
    }

    #[cfg(test)]
    fn pixels(&self, w: i32, h: i32) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h.min(self.h) {
            let row = unsafe { std::slice::from_raw_parts(self.bits.add((y * self.w * 4) as usize), (w.min(self.w) * 4) as usize) };
            out.extend_from_slice(row);
        }
        out
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

struct Renderer {
    factory: ID2D1Factory,
    target: ID2D1DCRenderTarget,
    stroke: ID2D1StrokeStyle,
    dib: Option<Dib>,
}

impl Renderer {
    fn new() -> Result<Self> {
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let target = factory.CreateDCRenderTarget(&props)?;
            let round = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 10.0,
                dashStyle: D2D1_DASH_STYLE_SOLID,
                dashOffset: 0.0,
            };
            let stroke = factory.CreateStrokeStyle(&round, None)?;
            Ok(Self { factory, target, stroke, dib: None })
        }
    }

    fn render(&mut self, spec: RenderSpec) -> Result<&Dib> {
        let w = spec.width.max(1);
        let h = spec.height.max(1);
        if self.dib.as_ref().is_none_or(|d| d.w < w || d.h < h) {
            let cw = self.dib.as_ref().map_or(0, |d| d.w).max(w);
            let ch = self.dib.as_ref().map_or(0, |d| d.h).max(h);
            self.dib = Some(Dib::new(cw, ch)?);
        }
        let dib = self.dib.as_ref().expect("allocated above");
        let t = &self.target;
        let s = spec.scale;
        let radius = ((px(PILL_HEIGHT, s) as f32 - 1.0) / 2.0).min((h as f32 - 1.0) / 2.0);
        let pill_rect = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F { left: 0.5, top: 0.5, right: w as f32 - 0.5, bottom: h as f32 - 0.5 },
            radiusX: radius,
            radiusY: radius,
        };
        unsafe {
            t.BindDC(dib.dc, &RECT { left: 0, top: 0, right: dib.w, bottom: dib.h })?;
            t.BeginDraw();
            t.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            t.Clear(Some(&D2D1_COLOR_F::default()));

            let brush = t.CreateSolidColorBrush(&rgba(PILL_BG_RGB, 1.0), None)?;
            t.FillRoundedRectangle(&pill_rect, &brush);
            brush.SetColor(&rgba(ICON_ALWAYS_RGB, 0.22));
            t.DrawRoundedRectangle(&pill_rect, &brush, 1.0, &self.stroke);

            let (mic_cx, mic_cy) = icon_center(spec.width, spec.height, s, HitTarget::Mic);
            self.draw_mic_button(&brush, mic_cx, mic_cy, spec)?;

            if spec.show_cancel {
                let (cancel_cx, cancel_cy) = icon_center(spec.width, spec.height, s, HitTarget::Cancel);
                self.draw_cancel_button(&brush, cancel_cx, cancel_cy, spec);
            }

            t.EndDraw(None, None)?;
        }
        Ok(self.dib.as_ref().expect("allocated above"))
    }

    unsafe fn draw_mic_button(
        &self,
        brush: &ID2D1SolidColorBrush,
        cx: f32,
        cy: f32,
        spec: RenderSpec,
    ) -> Result<()> {
        let t = &self.target;
        let s = spec.scale;
        let interactive = matches!(spec.mic_mode, MicMode::Toggle);
        let hover = interactive && spec.hover == HitTarget::Mic;
        let pressed = interactive && spec.pressed == HitTarget::Mic;

        let bg = if spec.recording {
            Some(rgba(ICON_REC_RGB, if pressed { 0.24 } else if hover { 0.20 } else { 0.14 }))
        } else if pressed {
            Some(rgba((0, 0, 0), 0.14))
        } else if hover {
            Some(rgba((0, 0, 0), 0.08))
        } else {
            None
        };
        if let Some(color) = bg {
            let r = 12.0 * s;
            unsafe {
                brush.SetColor(&color);
                t.FillEllipse(&D2D1_ELLIPSE { point: v(cx, cy), radiusX: r, radiusY: r }, brush);
            }
        }

        let icon_color = match spec.mic_mode {
            MicMode::Unavailable => ICON_DISABLED_RGB,
            MicMode::Always => ICON_ALWAYS_RGB,
            MicMode::Toggle if spec.recording => ICON_REC_RGB,
            MicMode::Toggle if hover || pressed => ICON_HOVER_RGB,
            MicMode::Toggle => ICON_IDLE_RGB,
        };
        let stroke_w = (1.25 * s).max(1.0);
        unsafe {
            brush.SetColor(&rgba(icon_color, 1.0));
            let cap_rx = 2.55 * s;
            let capsule = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cx - cap_rx,
                    top: cy - 6.5 * s,
                    right: cx + cap_rx,
                    bottom: cy + 1.4 * s,
                },
                radiusX: cap_rx,
                radiusY: cap_rx,
            };
            t.DrawRoundedRectangle(&capsule, brush, stroke_w, &self.stroke);

            let arc_rx = 5.0 * s;
            let arc_ry = 4.4 * s;
            let arc_cy = cy + 0.1 * s;
            let path = self.factory.CreatePathGeometry()?;
            let sink = path.Open()?;
            sink.BeginFigure(v(cx - arc_rx, cy - 0.9 * s), D2D1_FIGURE_BEGIN_HOLLOW);
            let mut pts = Vec::with_capacity(26);
            pts.push(v(cx - arc_rx, arc_cy));
            const STEPS: usize = 24;
            for i in 1..=STEPS {
                let theta = std::f32::consts::PI * (1.0 - i as f32 / STEPS as f32);
                pts.push(v(cx + arc_rx * theta.cos(), arc_cy + arc_ry * theta.sin()));
            }
            pts.push(v(cx + arc_rx, cy - 0.9 * s));
            sink.AddLines(&pts);
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            sink.Close()?;
            t.DrawGeometry(&path, brush, stroke_w, &self.stroke);

            let stem_top = arc_cy + arc_ry;
            t.DrawLine(v(cx, stem_top), v(cx, stem_top + 2.4 * s), brush, stroke_w, &self.stroke);

            if matches!(spec.mic_mode, MicMode::Unavailable) {
                t.DrawLine(v(cx - 5.5 * s, cy - 5.5 * s), v(cx + 5.5 * s, cy + 5.5 * s), brush, stroke_w, &self.stroke);
            }
        }
        Ok(())
    }

    unsafe fn draw_cancel_button(&self, brush: &ID2D1SolidColorBrush, cx: f32, cy: f32, spec: RenderSpec) {
        let t = &self.target;
        let s = spec.scale;
        let hover = spec.hover == HitTarget::Cancel;
        let pressed = spec.pressed == HitTarget::Cancel;
        if hover || pressed {
            let r = 11.0 * s;
            unsafe {
                brush.SetColor(&rgba(ICON_REC_RGB, if pressed { 0.20 } else { 0.12 }));
                t.FillEllipse(&D2D1_ELLIPSE { point: v(cx, cy), radiusX: r, radiusY: r }, brush);
            }
        }
        let stroke_w = (1.35 * s).max(1.0);
        let d = 3.8 * s;
        let color = if hover || pressed { ICON_REC_RGB } else { ICON_IDLE_RGB };
        unsafe {
            brush.SetColor(&rgba(color, 1.0));
            t.DrawLine(v(cx - d, cy - d), v(cx + d, cy + d), brush, stroke_w, &self.stroke);
            t.DrawLine(v(cx + d, cy - d), v(cx - d, cy + d), brush, stroke_w, &self.stroke);
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct UiHandles {
    pill: usize,
    edit_host: usize,
    edit: usize,
    scale: f32,
}

struct DragState {
    start_cursor: POINT,
    start_origin: POINT,
    moved: bool,
}

struct State {
    hwnd: HWND,
    edit_host: HWND,
    edit: HWND,
    old_edit_proc: WNDPROC,
    font: HFONT,
    bg_brush: HBRUSH,
    line_height: i32,
    renderer: Renderer,
    events: UnboundedSender<Ev>,
    commands: Receiver<Command>,
    mic_mode: MicMode,
    status_text: String,
    recording: bool,
    busy: bool,
    hover: HitTarget,
    pressed: HitTarget,
    tracking_leave: bool,
    drag: Option<DragState>,
    custom_origin: Option<POINT>,
    pill_x: i32,
    pill_y: i32,
    layout: PillLayout,
    tray: bool,
    tray_icon: HICON,
    tray_icon_owned: bool,
    taskbar_created_msg: u32,
    ctx: crate::tray_windows::UiContext,
    scale: f32,
    preview: bool,
    syncing: bool,
}

thread_local! {
    static STATE: std::cell::RefCell<Option<State>> = const { std::cell::RefCell::new(None) };
}

fn px(value: i32, scale: f32) -> i32 {
    (value as f32 * scale).round() as i32
}

fn v(x: f32, y: f32) -> Vector2 {
    Vector2 { x, y }
}

fn rgb(c: (u8, u8, u8)) -> COLORREF {
    COLORREF(c.0 as u32 | ((c.1 as u32) << 8) | ((c.2 as u32) << 16))
}

fn rgba(c: (u8, u8, u8), a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: c.0 as f32 / 255.0, g: c.1 as f32 / 255.0, b: c.2 as f32 / 255.0, a }
}

fn display_placeholder(status: &str) -> &str {
    let trimmed = status.trim();
    if trimmed.is_empty() {
        return DEFAULT_PLACEHOLDER;
    }
    if let Some(rest) = trimmed.strip_prefix("就绪 · ") {
        let rest = rest.trim();
        if !rest.is_empty() {
            return rest;
        }
    }
    trimmed
}

fn display_scale(at: POINT) -> Result<f32> {
    let monitor = unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST) };
    let (mut x, mut y) = (96, 96);
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y)? };
    Ok(x as f32 / 96.0)
}

fn icon_center(pill_w: i32, pill_h: i32, scale: f32, target: HitTarget) -> (f32, f32) {
    let base_h = px(PILL_HEIGHT, scale) as f32;
    let cy = (pill_h as f32 - base_h / 2.0).max(base_h / 2.0);
    // Snap vertical stem onto pixel center at 1x so the outlined mic renders symmetrically.
    let mic_cx = (pill_w as f32 - MIC_CENTER_RIGHT as f32 * scale).floor() + 0.5;
    match target {
        HitTarget::Mic => (mic_cx, cy),
        HitTarget::Cancel => ((mic_cx - CANCEL_GAP as f32 * scale).floor() + 0.5, cy),
        HitTarget::None => (0.0, 0.0),
    }
}

fn hit_test_buttons(x: i32, y: i32, pill_w: i32, pill_h: i32, scale: f32, show_cancel: bool) -> HitTarget {
    let r = px(BTN_HIT_RADIUS, scale) as f32;
    let r2 = r * r;
    let (fx, fy) = (x as f32, y as f32);
    let (mx, my) = icon_center(pill_w, pill_h, scale, HitTarget::Mic);
    let mic_band_y = (fy - my).abs() <= px(PILL_HEIGHT / 2, scale) as f32;
    if (fx - mx).powi(2) + (fy - my).powi(2) <= r2 || (fx >= pill_w as f32 - px(34, scale) as f32 && mic_band_y) {
        return HitTarget::Mic;
    }
    if show_cancel {
        let (cx, cy) = icon_center(pill_w, pill_h, scale, HitTarget::Cancel);
        if (fx - cx).powi(2) + (fy - cy).powi(2) <= r2 {
            return HitTarget::Cancel;
        }
    }
    HitTarget::None
}

fn compute_layout(scale: f32, line_height: i32, content_lines: i32, show_cancel: bool) -> PillLayout {
    let pill_w = px(PILL_WIDTH, scale);
    let line_h = line_height.max(px(16, scale));
    let min_pill_h = px(PILL_HEIGHT, scale).max(line_h + px(12, scale));
    let v_pad = ((min_pill_h - line_h) / 2).max(px(6, scale));
    let visible_lines = content_lines.clamp(1, MAX_VISIBLE_LINES);
    let edit_h = if visible_lines == 1 { line_h } else { visible_lines * line_h + px(2, scale) };
    let pill_h = if visible_lines == 1 { min_pill_h } else { edit_h + v_pad * 2 };
    let edit_x = px(PAD_LEFT, scale);
    let edit_y = if visible_lines == 1 { (pill_h - edit_h) / 2 } else { v_pad };
    let right_reserve = px(if show_cancel { EDIT_RIGHT_BUSY } else { EDIT_RIGHT_IDLE }, scale);
    let edit_w = (pill_w - edit_x - right_reserve).max(px(60, scale));
    PillLayout { pill_w, pill_h, edit_x, edit_y, edit_w, edit_h, visible_lines }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PillPlacement {
    pill_x: i32,
    pill_y: i32,
}

fn pill_placement(monitor: RECT, work: RECT, scale: f32, pill_h: i32, preview: bool) -> PillPlacement {
    let pill_width = px(PILL_WIDTH, scale);
    let horizontal = if preview { work } else { monitor };
    let offset = if preview { px(PREVIEW_OFFSET, scale) } else { 0 };
    let desired_x = (horizontal.left + horizontal.right - pill_width) / 2 + offset;
    let pill_x = if preview {
        desired_x.clamp(work.left, (work.right - pill_width).max(work.left))
    } else {
        desired_x
    };
    let desired_y = monitor.top + px(TOP_GAP, scale);
    let pill_y = if preview {
        desired_y.clamp(work.top, (work.bottom - pill_h).max(work.top))
    } else {
        desired_y
    };
    PillPlacement { pill_x, pill_y }
}

fn create_ui_font(scale: f32) -> Result<(HFONT, i32)> {
    unsafe {
        let font = CreateFontW(
            -px(FONT_SIZE_DIP, scale).max(10),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            FONT_FAMILY,
        );
        if font.is_invalid() {
            bail!("无法创建悬浮窗字体");
        }
        let line_height = measure_font_line_height(font, scale);
        Ok((font, line_height))
    }
}

fn measure_font_line_height(font: HFONT, scale: f32) -> i32 {
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return px(19, scale);
        }
        let old = SelectObject(dc, font.into());
        let mut tm = TEXTMETRICW::default();
        let ok = GetTextMetricsW(dc, &mut tm).as_bool();
        let _ = SelectObject(dc, old);
        let _ = DeleteDC(dc);
        if ok && tm.tmHeight > 0 { tm.tmHeight } else { px(19, scale) }
    }
}

fn register_classes(module: HMODULE) -> Result<()> {
    unsafe {
        let pill_class = WNDCLASSW {
            lpfnWndProc: Some(pill_proc),
            hInstance: module.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("fish-skydive floating input"),
            ..Default::default()
        };
        if RegisterClassW(&pill_class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            bail!("无法注册悬浮窗窗口类");
        }
        let editor_class = WNDCLASSW {
            lpfnWndProc: Some(editor_host_proc),
            hInstance: module.into(),
            hCursor: LoadCursorW(None, IDC_IBEAM)?,
            lpszClassName: w!("fish-skydive floating editor"),
            ..Default::default()
        };
        if RegisterClassW(&editor_class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            bail!("无法注册悬浮输入宿主窗口类");
        }
    }
    Ok(())
}

struct Pill {
    hwnd: HWND,
    tray: bool,
}

impl Pill {
    fn new(
        events: UnboundedSender<Ev>,
        commands: Receiver<Command>,
        mic_mode: MicMode,
        preview: bool,
        ctx: crate::tray_windows::UiContext,
    ) -> Result<Self> {
        let screen = unsafe {
            RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }
        };
        let center = POINT { x: (screen.left + screen.right) / 2, y: (screen.top + screen.bottom) / 2 };
        let monitor = unsafe { MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST) };
        let mut monitor_info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !unsafe { GetMonitorInfoW(monitor, &mut monitor_info) }.as_bool() {
            bail!("无法查询悬浮窗显示器");
        }
        let scale = display_scale(center)?;
        let renderer = Renderer::new()?;
        let (font, line_height) = create_ui_font(scale)?;
        let bg_brush = unsafe { CreateSolidBrush(rgb(PILL_BG_RGB)) };
        if bg_brush.is_invalid() {
            unsafe { let _ = DeleteObject(font.into()); }
            bail!("无法创建悬浮窗画刷");
        }
        let layout = compute_layout(scale, line_height, 1, false);
        let placement = pill_placement(monitor_info.rcMonitor, monitor_info.rcWork, scale, layout.pill_h, preview);
        let module = unsafe { GetModuleHandleW(None)? };
        register_classes(module)?;

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("fish-skydive floating input"),
                w!("fish-skydive"),
                WS_POPUP,
                placement.pill_x,
                placement.pill_y,
                layout.pill_w,
                layout.pill_h,
                None,
                None,
                Some(module.into()),
                None,
            )
        };
        let hwnd = match hwnd {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = DeleteObject(font.into());
                    let _ = DeleteObject(bg_brush.into());
                }
                return Err(e.into());
            }
        };

        let edit_host = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("fish-skydive floating editor"),
                w!(""),
                WS_POPUP | WS_CLIPSIBLINGS,
                placement.pill_x + layout.edit_x,
                placement.pill_y + layout.edit_y,
                layout.edit_w,
                layout.edit_h,
                Some(hwnd),
                None,
                Some(module.into()),
                None,
            )
        };
        let edit_host = match edit_host {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                    let _ = DeleteObject(font.into());
                    let _ = DeleteObject(bg_brush.into());
                }
                return Err(e.into());
            }
        };

        let edit = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("EDIT"),
                w!(""),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE((ES_MULTILINE | ES_LEFT | ES_AUTOVSCROLL) as u32),
                0,
                0,
                layout.edit_w,
                layout.edit_h,
                Some(edit_host),
                Some(HMENU(ID_INPUT as *mut c_void)),
                Some(module.into()),
                None,
            )
        };
        let edit = match edit {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(edit_host);
                    let _ = DestroyWindow(hwnd);
                    let _ = DeleteObject(font.into());
                    let _ = DeleteObject(bg_brush.into());
                }
                return Err(e.into());
            }
        };

        let old_edit_proc = unsafe {
            SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            let margin = px(1, scale).max(1) as isize;
            SendMessageW(edit, EM_SETMARGINS, Some(WPARAM((EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize)), Some(LPARAM(margin | (margin << 16))));
            let prev = SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_subclass_proc as *const () as isize);
            std::mem::transmute::<isize, WNDPROC>(prev)
        };

        let (tray_icon, tray_icon_owned) = match load_embedded_app_icon(module).or_else(create_tray_icon) {
            Some(icon) => (icon, true),
            None => (unsafe { LoadIconW(None, IDI_APPLICATION)? }, false),
        };
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        unsafe {
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(tray_icon.0 as isize)));
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(tray_icon.0 as isize)));
        }

        STATE.with(|slot| {
            *slot.borrow_mut() = Some(State {
                hwnd,
                edit_host,
                edit,
                old_edit_proc,
                font,
                bg_brush,
                line_height,
                renderer,
                events,
                commands,
                mic_mode,
                status_text: "正在启动".into(),
                recording: false,
                busy: false,
                hover: HitTarget::None,
                pressed: HitTarget::None,
                tracking_leave: false,
                drag: None,
                custom_origin: None,
                pill_x: placement.pill_x,
                pill_y: placement.pill_y,
                layout,
                tray: false,
                tray_icon,
                tray_icon_owned,
                taskbar_created_msg,
                ctx,
                scale,
                preview,
                syncing: false,
            });
        });

        if let Err(e) = paint_layered_pill() {
            cleanup_windows(hwnd, edit_host);
            return Err(e);
        }
        apply_edit_rect(edit, layout, scale);
        unsafe {
            if SetTimer(Some(hwnd), TIMER, 30, None) == 0 {
                cleanup_windows(hwnd, edit_host);
                bail!("无法启动悬浮窗消息计时器");
            }
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_NOACTIVATE);
            let _ = SetWindowPos(edit_host, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
            let _ = SetFocus(Some(edit));
        }
        Ok(Self { hwnd, tray: false })
    }

    fn add_tray(&mut self) -> Result<()> {
        let (icon, status) = STATE.with_borrow(|slot| {
            slot.as_ref()
                .map(|s| (s.tray_icon, s.status_text.clone()))
                .unwrap_or_else(|| (HICON::default(), String::new()))
        });
        let data = tray_data(self.hwnd, icon, &format_tray_tip(&status));
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
            bail!("无法创建托盘图标");
        }
        self.tray = true;
        STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.tray = true;
            }
        });
        Ok(())
    }

    fn remove_tray(&mut self) {
        if self.tray {
            self.tray = false;
            STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.tray = false;
                }
            });
            let data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: TRAY_ID,
                ..Default::default()
            };
            if !unsafe { Shell_NotifyIconW(NIM_DELETE, &data) }.as_bool() {
                eprintln!("无法移除 fish-skydive 托盘图标");
            }
        }
    }
}

impl Drop for Pill {
    fn drop(&mut self) {
        self.remove_tray();
        let edit_host = STATE.with_borrow(|slot| slot.as_ref().map(|s| s.edit_host).unwrap_or_default());
        cleanup_windows(self.hwnd, edit_host);
    }
}

fn cleanup_windows(hwnd: HWND, edit_host: HWND) {
    crate::tray_windows::close_all();
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER);
        if IsWindow(Some(edit_host)).as_bool() {
            let _ = DestroyWindow(edit_host);
        }
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
    }
    STATE.with(|slot| {
        if let Some(state) = slot.borrow_mut().take() {
            unsafe {
                if !state.font.is_invalid() {
                    let _ = DeleteObject(state.font.into());
                }
                if !state.bg_brush.is_invalid() {
                    let _ = DeleteObject(state.bg_brush.into());
                }
                if state.tray_icon_owned && !state.tray_icon.is_invalid() {
                    let _ = DestroyIcon(state.tray_icon);
                }
            }
        }
    });
}

fn render_spec_of(state: &State) -> RenderSpec {
    RenderSpec {
        width: state.layout.pill_w,
        height: state.layout.pill_h,
        scale: state.scale,
        mic_mode: state.mic_mode,
        recording: state.recording,
        show_cancel: state.busy && !state.recording,
        hover: state.hover,
        pressed: state.pressed,
    }
}

fn paint_layered_pill() -> Result<()> {
    STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(state) = slot.as_mut() else { return Ok(()) };
        let spec = render_spec_of(state);
        let dib = state.renderer.render(spec)?;
        let pos = POINT { x: state.pill_x, y: state.pill_y };
        let size = SIZE { cx: spec.width, cy: spec.height };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            UpdateLayeredWindow(
                state.hwnd,
                None,
                Some(&pos),
                Some(&size),
                Some(dib.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )?;
        }
        Ok(())
    })
}

fn apply_edit_rect(edit: HWND, layout: PillLayout, scale: f32) {
    let pad_x = px(1, scale).max(1);
    let rect = RECT {
        left: pad_x,
        top: 0,
        right: (layout.edit_w - pad_x).max(pad_x + 1),
        bottom: layout.edit_h.max(1),
    };
    unsafe {
        SendMessageW(edit, EM_SETRECTNP, Some(WPARAM(0)), Some(LPARAM(&rect as *const RECT as isize)));
    }
}

fn sync_layout() {
    let snapshot = STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let state = slot.as_mut()?;
        if state.syncing {
            return None;
        }
        state.syncing = true;
        Some((
            state.hwnd,
            state.edit_host,
            state.edit,
            state.font,
            state.scale,
            state.line_height,
            state.busy && !state.recording,
            state.status_text.clone(),
            state.layout,
        ))
    });
    let Some((_hwnd, edit_host, edit, font, scale, line_height, show_cancel, status_text, old_layout)) = snapshot else {
        return;
    };

    let base_layout = compute_layout(scale, line_height, 1, show_cancel);
    if base_layout.edit_w != old_layout.edit_w {
        unsafe {
            let _ = SetWindowPos(edit, None, 0, 0, base_layout.edit_w, old_layout.edit_h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        apply_edit_rect(edit, PillLayout { edit_h: old_layout.edit_h, ..base_layout }, scale);
    }

    let text_len = unsafe { GetWindowTextLengthW(edit) };
    let ime_bytes = ime_composition_bytes(edit);
    let content_lines = if text_len > 0 || ime_bytes > 0 {
        unsafe { (SendMessageW(edit, EM_GETLINECOUNT, Some(WPARAM(0)), Some(LPARAM(0))).0 as i32).max(1) }
    } else {
        1
    };
    let _ = (font, status_text);
    let new_layout = compute_layout(scale, line_height, content_lines, show_cancel);

    let (layout_changed, pill_x, pill_y) = STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(state) = slot.as_mut() else { return (false, 0, 0) };
        let changed = state.layout != new_layout;
        state.layout = new_layout;
        (changed, state.pill_x, state.pill_y)
    });

    if layout_changed {
        let _ = paint_layered_pill();
        unsafe {
            let _ = SetWindowPos(
                edit_host,
                Some(HWND_TOPMOST),
                pill_x + new_layout.edit_x,
                pill_y + new_layout.edit_y,
                new_layout.edit_w,
                new_layout.edit_h,
                SWP_NOACTIVATE,
            );
            let _ = SetWindowPos(
                edit,
                None,
                0,
                0,
                new_layout.edit_w,
                new_layout.edit_h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        apply_edit_rect(edit, new_layout, scale);
    }

    unsafe {
        if content_lines <= MAX_VISIBLE_LINES {
            let first = SendMessageW(edit, EM_GETFIRSTVISIBLELINE, Some(WPARAM(0)), Some(LPARAM(0))).0 as i32;
            if first > 0 {
                SendMessageW(edit, EM_LINESCROLL, Some(WPARAM(0)), Some(LPARAM(-first as isize)));
            }
        } else {
            SendMessageW(edit, EM_SCROLLCARET, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        if layout_changed || text_len == 0 {
            let _ = InvalidateRect(Some(edit), None, true);
        }
    }

    STATE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            state.syncing = false;
        }
    });
}

fn move_windows_to(x: i32, y: i32) {
    let info = STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let state = slot.as_mut()?;
        state.pill_x = x;
        state.pill_y = y;
        Some((state.hwnd, state.edit_host, state.layout))
    });
    let Some((hwnd, edit_host, layout)) = info else { return };
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
        let _ = SetWindowPos(
            edit_host,
            Some(HWND_TOPMOST),
            x + layout.edit_x,
            y + layout.edit_y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// Load the DPI-matched icon resource (ID 1) embedded in `fish-skydive.exe` when available.
fn load_embedded_app_icon(module: HMODULE) -> Option<HICON> {
    unsafe {
        let cx = GetSystemMetrics(SM_CXSMICON).max(16);
        let cy = GetSystemMetrics(SM_CYSMICON).max(16);
        let handle = LoadImageW(Some(module.into()), PCWSTR(1 as *const u16), IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR).ok()?;
        if handle.is_invalid() {
            return None;
        }
        Some(HICON(handle.0))
    }
}

/// Render a crisp 32x32 anti-aliased ARGB tray icon (sky-to-ocean circle with a diving fish emblem).
fn create_tray_icon() -> Option<HICON> {
    const SIZE: i32 = 32;
    let head = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: SIZE,
        biHeight: -SIZE,
        biPlanes: 1,
        biBitCount: 32,
        ..Default::default()
    };
    unsafe {
        let mut bits = std::ptr::null_mut();
        let color_bmp = CreateDIBSection(
            None,
            &BITMAPINFO { bmiHeader: head, ..Default::default() },
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
        .ok()?;
        if bits.is_null() {
            let _ = DeleteObject(color_bmp.into());
            return None;
        }
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u8>(), (SIZE * SIZE * 4) as usize);
        let center = SIZE as f32 * 0.5;
        let radius = SIZE as f32 * 0.46;
        let (sin_a, cos_a) = 0.49_f32.sin_cos();

        for y in 0..SIZE {
            for x in 0..SIZE {
                let mut sum_r = 0.0_f32;
                let mut sum_g = 0.0_f32;
                let mut sum_b = 0.0_f32;
                let mut sum_a = 0.0_f32;
                for sy in 0..4 {
                    for sx in 0..4 {
                        let px = x as f32 + (sx as f32 + 0.5) * 0.25;
                        let py = y as f32 + (sy as f32 + 0.5) * 0.25;
                        let nx = (px - center) / radius;
                        let ny = (py - center) / radius;
                        let dist = (nx * nx + ny * ny).sqrt();
                        if dist > 1.0 {
                            continue;
                        }
                        let t = ((nx * 0.35 + ny * 0.65) * 0.5 + 0.5).clamp(0.0, 1.0);
                        let mut bg_r = 56.0 + (29.0 - 56.0) * t;
                        let mut bg_g = 189.0 + (78.0 - 189.0) * t;
                        let mut bg_b = 248.0 + (216.0 - 248.0) * t;
                        if dist > 0.91 {
                            let rim = ((dist - 0.91) / 0.09).clamp(0.0, 1.0) * 0.26;
                            bg_r += (255.0 - bg_r) * rim;
                            bg_g += (255.0 - bg_g) * rim;
                            bg_b += (255.0 - bg_b) * rim;
                        }

                        let u = nx * cos_a + ny * sin_a;
                        let v = -nx * sin_a + ny * cos_a;
                        let in_body = ((u - 0.14) / 0.48).powi(2) + (v / 0.28).powi(2) <= 1.0;
                        let in_tail = u >= -0.66
                            && u <= -0.18
                            && v.abs() <= (-u - 0.12) * 0.72
                            && !(u < -0.47 && v.abs() < (-0.47 - u) * 0.95);
                        let in_dorsal = u >= -0.14
                            && u <= 0.22
                            && v <= -0.18
                            && v >= -0.40
                            && (-v - 0.18) <= (0.22 - u) * 0.62
                            && (-v - 0.18) <= (u + 0.18) * 1.4;
                        let in_eye = (u - 0.36).powi(2) + (v + 0.06).powi(2) <= 0.085_f32.powi(2);

                        let (r, g, b) = if (in_body || in_tail || in_dorsal) && !in_eye {
                            (255.0, 255.0, 255.0)
                        } else {
                            (bg_r, bg_g, bg_b)
                        };
                        sum_r += r;
                        sum_g += g;
                        sum_b += b;
                        sum_a += 1.0;
                    }
                }
                let idx = ((y * SIZE + x) * 4) as usize;
                if sum_a > 0.0 {
                    pixels[idx] = (sum_b / sum_a).round().clamp(0.0, 255.0) as u8;
                    pixels[idx + 1] = (sum_g / sum_a).round().clamp(0.0, 255.0) as u8;
                    pixels[idx + 2] = (sum_r / sum_a).round().clamp(0.0, 255.0) as u8;
                    pixels[idx + 3] = ((sum_a / 16.0) * 255.0).round().clamp(0.0, 255.0) as u8;
                } else {
                    pixels[idx..idx + 4].fill(0);
                }
            }
        }

        let mask_bytes = [0u8; (SIZE * SIZE / 8) as usize];
        let mask_bmp = CreateBitmap(SIZE, SIZE, 1, 1, Some(mask_bytes.as_ptr().cast()));
        if mask_bmp.is_invalid() {
            let _ = DeleteObject(color_bmp.into());
            return None;
        }
        let info = ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: mask_bmp, hbmColor: color_bmp };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(mask_bmp.into());
        let _ = DeleteObject(color_bmp.into());
        icon
    }
}

fn format_tray_tip(status: &str) -> String {
    let brief = status.trim();
    if brief.is_empty() {
        "fish-skydive · 后台运行中（点击显示问答窗口）".into()
    } else {
        format!("fish-skydive · {brief}")
    }
}

fn write_tray_tip(dst: &mut [u16; 128], tip_text: &str) {
    dst.fill(0);
    for (slot, unit) in dst.iter_mut().take(127).zip(tip_text.encode_utf16()) {
        *slot = unit;
    }
}

fn tray_data(hwnd: HWND, icon: HICON, tip_text: &str) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    write_tray_tip(&mut data.szTip, tip_text);
    data
}

fn update_tray_tip(hwnd: HWND, status: &str) {
    let active = STATE.with_borrow(|slot| slot.as_ref().is_some_and(|s| s.tray));
    if !active {
        return;
    }
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: NIF_TIP | NIF_SHOWTIP,
        ..Default::default()
    };
    write_tray_tip(&mut data.szTip, &format_tray_tip(status));
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

fn restore_tray_icon(hwnd: HWND) {
    let info = STATE.with_borrow(|slot| {
        slot.as_ref()
            .filter(|s| s.tray)
            .map(|s| (s.tray_icon, s.status_text.clone()))
    });
    let Some((icon, status)) = info else { return };
    let data = tray_data(hwnd, icon, &format_tray_tip(&status));
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &data);
    }
}

fn send_event(_hwnd: HWND, event: Event) -> bool {
    let events = STATE.with_borrow(|slot| slot.as_ref().map(|state| state.events.clone()));
    let Some(events) = events else { return false };
    if events.send(Ev::Floating(event)).is_ok() {
        true
    } else {
        STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.status_text = "任务已退出".into();
            }
        });
        sync_layout();
        false
    }
}

fn show_pill(hwnd: HWND) {
    let info = STATE.with_borrow(|slot| slot.as_ref().map(|state| (state.edit_host, state.edit)));
    let Some((edit_host, edit)) = info else { return };
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_NOACTIVATE);
        let _ = ShowWindow(edit_host, SW_SHOW);
        let _ = SetWindowPos(edit_host, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
        let _ = SetForegroundWindow(edit_host);
        let _ = SetFocus(Some(edit));
    }
}

fn hide_pill(hwnd: HWND) {
    let edit_host = STATE.with_borrow(|slot| slot.as_ref().map(|state| state.edit_host).unwrap_or_default());
    unsafe {
        let _ = ShowWindow(edit_host, SW_HIDE);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

fn tray_menu(hwnd: HWND) -> Result<()> {
    unsafe {
        let menu = CreatePopupMenu()?;
        let visible = IsWindowVisible(hwnd).as_bool();
        let info = STATE.with_borrow(|slot| {
            slot.as_ref().map(|s| (s.status_text.clone(), s.ctx.clone(), s.events.clone(), s.tray_icon, s.scale))
        });
        let status = info.as_ref().map(|i| i.0.as_str()).unwrap_or("");
        let header: Vec<u16> = format_tray_tip(status).encode_utf16().chain(std::iter::once(0)).collect();
        let toggle: Vec<u16> = (if visible { "隐藏问答窗口" } else { "显示问答窗口" })
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let cfg_item: Vec<u16> = "配置模型与 API 密钥...".encode_utf16().chain(std::iter::once(0)).collect();
        let log_item: Vec<u16> = "查看实时日志...".encode_utf16().chain(std::iter::once(0)).collect();
        let exit: Vec<u16> = "退出 fish-skydive".encode_utf16().chain(std::iter::once(0)).collect();
        let built = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(header.as_ptr()))
            .and_then(|_| AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()))
            .and_then(|_| AppendMenuW(menu, MF_STRING, MENU_SHOW, PCWSTR(toggle.as_ptr())))
            .and_then(|_| AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()))
            .and_then(|_| AppendMenuW(menu, MF_STRING, MENU_CONFIG, PCWSTR(cfg_item.as_ptr())))
            .and_then(|_| AppendMenuW(menu, MF_STRING, MENU_LOG, PCWSTR(log_item.as_ptr())))
            .and_then(|_| AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()))
            .and_then(|_| AppendMenuW(menu, MF_STRING, MENU_EXIT, PCWSTR(exit.as_ptr())));
        if let Err(e) = built {
            let _ = DestroyMenu(menu);
            return Err(e.into());
        }
        let mut at = POINT::default();
        GetCursorPos(&mut at)?;
        let _ = SetForegroundWindow(hwnd);
        let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, Some(0), hwnd, None).0 as usize;
        let _ = DestroyMenu(menu);
        match choice {
            MENU_SHOW if visible => hide_pill(hwnd),
            MENU_SHOW => show_pill(hwnd),
            MENU_CONFIG => {
                if let Some((_, ctx, events, icon, scale)) = info {
                    crate::tray_windows::open_config_window(ctx, events, icon, scale);
                }
            }
            MENU_LOG => {
                if let Some((_, ctx, _, icon, scale)) = info {
                    crate::tray_windows::open_log_window(ctx, icon, scale);
                }
            }
            MENU_EXIT => request_exit(hwnd),
            _ => {}
        }
    }
    Ok(())
}

fn request_exit(hwnd: HWND) {
    let _ = send_event(hwnd, Event::Exit);
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

fn submit(hwnd: HWND) {
    let edit = STATE.with_borrow(|slot| slot.as_ref().map(|state| state.edit));
    let Some(edit) = edit else { return };
    let text = unsafe {
        let len = GetWindowTextLengthW(edit).max(0) as usize;
        let mut buffer = vec![0u16; len + 1];
        let written = GetWindowTextW(edit, &mut buffer).max(0) as usize;
        String::from_utf16_lossy(&buffer[..written])
    };
    let text = text.replace("\r\n", "\n").trim().to_string();
    if text.is_empty() {
        return;
    }
    if send_event(hwnd, Event::Submit(text)) {
        let _ = unsafe { SetWindowTextW(edit, w!("")) };
        sync_layout();
    }
}

fn toggle_mic(hwnd: HWND) {
    let info = STATE.with_borrow(|slot| slot.as_ref().map(|s| (matches!(s.mic_mode, MicMode::Toggle), s.recording)));
    let Some((true, recording)) = info else { return };
    if send_event(hwnd, Event::ToggleMic) {
        STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.recording = !recording;
            }
        });
        let _ = paint_layered_pill();
        sync_layout();
    }
}

fn poll_commands(hwnd: HWND) {
    let commands = STATE.with_borrow(|slot| {
        slot.as_ref().map(|state| state.commands.try_iter().collect::<Vec<_>>()).unwrap_or_default()
    });
    let mut dirty = false;
    for command in commands {
        match command {
            Command::State { text, recording, busy } => {
                STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.status_text = text;
                        state.recording = recording;
                        state.busy = busy;
                        if !(busy && !recording) {
                            if state.hover == HitTarget::Cancel {
                                state.hover = HitTarget::None;
                            }
                            if state.pressed == HitTarget::Cancel {
                                state.pressed = HitTarget::None;
                            }
                        }
                    }
                });
                dirty = true;
            }
            Command::MicMode(mode) => {
                STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.mic_mode = mode;
                    }
                });
                dirty = true;
            }
            Command::Quit => unsafe {
                let _ = DestroyWindow(hwnd);
                return;
            },
        }
    }
    if dirty {
        sync_layout();
        let _ = paint_layered_pill();
        let info = STATE.with_borrow(|slot| slot.as_ref().map(|s| (s.edit, s.status_text.clone())));
        if let Some((edit, status)) = info {
            update_tray_tip(hwnd, &status);
            unsafe {
                let _ = InvalidateRect(Some(edit), None, true);
            }
        }
    }
}

fn apply_dpi(scale: f32, monitor: RECT, work: RECT) -> Result<()> {
    let (new_font, new_line_h) = create_ui_font(scale)?;
    let (edit_host, edit, pill_x, pill_y, layout, old_font) = STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let state = slot.as_mut().context("悬浮窗状态不可用")?;
        let old_font = state.font;
        state.font = new_font;
        state.line_height = new_line_h;
        state.scale = scale;
        let show_cancel = state.busy && !state.recording;
        let base_layout = compute_layout(scale, new_line_h, state.layout.visible_lines, show_cancel);
        if let Some(origin) = state.custom_origin {
            state.pill_x = origin.x.clamp(work.left, (work.right - base_layout.pill_w).max(work.left));
            state.pill_y = origin.y.clamp(work.top, (work.bottom - base_layout.pill_h).max(work.top));
        } else {
            let placement = pill_placement(monitor, work, scale, base_layout.pill_h, state.preview);
            state.pill_x = placement.pill_x;
            state.pill_y = placement.pill_y;
        }
        state.layout = base_layout;
        Ok::<_, anyhow::Error>((state.edit_host, state.edit, state.pill_x, state.pill_y, base_layout, old_font))
    })?;
    // Release STATE borrow BEFORE SendMessageW so subclassed edit callbacks never hit RefCell re-entrancy.
    unsafe {
        SendMessageW(edit, WM_SETFONT, Some(WPARAM(new_font.0 as usize)), Some(LPARAM(1)));
        let margin = px(1, scale).max(1) as isize;
        SendMessageW(edit, EM_SETMARGINS, Some(WPARAM((EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize)), Some(LPARAM(margin | (margin << 16))));
        if !old_font.is_invalid() {
            let _ = DeleteObject(old_font.into());
        }
    }
    paint_layered_pill()?;
    unsafe {
        let _ = SetWindowPos(
            edit_host,
            Some(HWND_TOPMOST),
            pill_x + layout.edit_x,
            pill_y + layout.edit_y,
            layout.edit_w,
            layout.edit_h,
            SWP_NOACTIVATE,
        );
        let _ = SetWindowPos(edit, None, 0, 0, layout.edit_w, layout.edit_h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
    apply_edit_rect(edit, layout, scale);
    sync_layout();
    Ok(())
}

fn run_ui(
    events: UnboundedSender<Ev>,
    commands: Receiver<Command>,
    ready: Sender<Result<()>>,
    hwnd_slot: Arc<AtomicUsize>,
    mic_mode: MicMode,
    preview: bool,
    ctx: crate::tray_windows::UiContext,
) {
    let mut pill = match Pill::new(events, commands, mic_mode, preview, ctx) {
        Ok(pill) => pill,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    hwnd_slot.store(pill.hwnd.0 as usize, Ordering::Release);
    if let Err(e) = pill.add_tray() {
        hwnd_slot.store(0, Ordering::Release);
        let _ = ready.send(Err(e));
        return;
    }
    #[cfg(test)]
    run_message_loop(pill, ready, None);
    #[cfg(not(test))]
    run_message_loop(pill, ready);
    hwnd_slot.store(0, Ordering::Release);
}

fn run_message_loop(
    pill: Pill,
    ready: Sender<Result<()>>,
    #[cfg(test)] test_ready: Option<Sender<UiHandles>>,
) {
    #[cfg(test)]
    if let Some(test_ready) = test_ready {
        let handles = STATE.with_borrow(|slot| {
            let state = slot.as_ref()?;
            Some(UiHandles {
                pill: state.hwnd.0 as usize,
                edit_host: state.edit_host.0 as usize,
                edit: state.edit.0 as usize,
                scale: state.scale,
            })
        });
        if let Some(handles) = handles {
            let _ = test_ready.send(handles);
        }
    }
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 == 0 {
            break;
        }
        if result.0 == -1 {
            eprintln!("读取悬浮窗消息失败");
            break;
        }
        let edit = STATE.with_borrow(|slot| slot.as_ref().map(|state| state.edit).unwrap_or_default());
        unsafe {
            let is_enter = message.message == WM_KEYDOWN && message.wParam.0 == VK_RETURN.0 as usize;
            let editor_focused = GetFocus() == edit;
            let shift_down = is_enter && (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000 != 0);
            let composition_bytes = if is_enter && editor_focused { ime_composition_bytes(edit) } else { 0 };
            if should_submit_enter(
                is_enter,
                shift_down,
                composition_bytes,
                message.lParam.0 & (1 << 30) != 0,
                editor_focused,
            ) {
                submit(pill.hwnd);
                continue;
            }
            if crate::tray_windows::handle_dialog_message(&mut message) {
                continue;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

fn ime_composition_bytes(edit: HWND) -> i32 {
    let context = unsafe { ImmGetContext(edit) };
    if context.0.is_null() {
        return 0;
    }
    let bytes = unsafe { ImmGetCompositionStringW(context, GCS_COMPSTR, None, 0) };
    let released = unsafe { ImmReleaseContext(edit, context) }.as_bool();
    if bytes < 0 {
        eprintln!("无法查询输入法组合状态");
    }
    if !released {
        eprintln!("无法释放输入法上下文");
    }
    if released { bytes } else { -1 }
}

fn should_submit_enter(is_enter: bool, shift_down: bool, composition_bytes: i32, repeated: bool, editor_focused: bool) -> bool {
    is_enter && !shift_down && composition_bytes == 0 && !repeated && editor_focused
}

fn cursor_xy(l: LPARAM) -> (i32, i32) {
    ((l.0 as u32 & 0xffff) as i16 as i32, ((l.0 as u32 >> 16) & 0xffff) as i16 as i32)
}

extern "system" fn pill_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pill_proc_inner(hwnd, msg, w, l)))
        .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, w, l) })
}

fn pill_proc_inner(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            let (x, y) = cursor_xy(l);
            let drag_move = STATE.with(|slot| {
                let mut slot = slot.borrow_mut();
                let state = slot.as_mut()?;
                if !state.tracking_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                        state.tracking_leave = true;
                    }
                }
                if let Some(drag) = state.drag.as_mut() {
                    let mut pt = POINT::default();
                    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                        let dx = pt.x - drag.start_cursor.x;
                        let dy = pt.y - drag.start_cursor.y;
                        if drag.moved || dx.abs() > DRAG_THRESHOLD || dy.abs() > DRAG_THRESHOLD {
                            drag.moved = true;
                            let next = POINT { x: drag.start_origin.x + dx, y: drag.start_origin.y + dy };
                            state.custom_origin = Some(next);
                            return Some(next);
                        }
                    }
                }
                None
            });
            if let Some(next) = drag_move {
                move_windows_to(next.x, next.y);
                return LRESULT(0);
            }
            let hover_changed = STATE.with(|slot| {
                let mut slot = slot.borrow_mut();
                let Some(state) = slot.as_mut() else { return false };
                let hit = hit_test_buttons(x, y, state.layout.pill_w, state.layout.pill_h, state.scale, state.busy && !state.recording);
                if state.hover != hit {
                    state.hover = hit;
                    true
                } else {
                    false
                }
            });
            if hover_changed {
                let _ = paint_layered_pill();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let changed = STATE.with(|slot| {
                let mut slot = slot.borrow_mut();
                let Some(state) = slot.as_mut() else { return false };
                state.tracking_leave = false;
                let was_hot = state.hover != HitTarget::None;
                state.hover = HitTarget::None;
                was_hot
            });
            if changed {
                let _ = paint_layered_pill();
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hand = STATE.with_borrow(|slot| {
                slot.as_ref().is_some_and(|s| {
                    s.hover == HitTarget::Cancel || (s.hover == HitTarget::Mic && matches!(s.mic_mode, MicMode::Toggle))
                })
            });
            unsafe {
                if let Ok(cursor) = LoadCursorW(None, if hand { IDC_HAND } else { IDC_ARROW }) {
                    SetCursor(Some(cursor));
                    return LRESULT(1);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = cursor_xy(l);
            let mut cursor = POINT::default();
            let _ = unsafe { GetCursorPos(&mut cursor) };
            let repaint = STATE.with(|slot| {
                let mut slot = slot.borrow_mut();
                let Some(state) = slot.as_mut() else { return false };
                let hit = hit_test_buttons(x, y, state.layout.pill_w, state.layout.pill_h, state.scale, state.busy && !state.recording);
                let actionable = match hit {
                    HitTarget::Mic => matches!(state.mic_mode, MicMode::Toggle),
                    HitTarget::Cancel => state.busy && !state.recording,
                    HitTarget::None => false,
                };
                if actionable {
                    state.pressed = hit;
                    state.hover = hit;
                    state.drag = None;
                    true
                } else {
                    state.pressed = HitTarget::None;
                    state.drag = Some(DragState {
                        start_cursor: cursor,
                        start_origin: POINT { x: state.pill_x, y: state.pill_y },
                        moved: false,
                    });
                    false
                }
            });
            unsafe { let _ = SetCapture(hwnd); }
            if repaint {
                let _ = paint_layered_pill();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = cursor_xy(l);
            // Read and consume captured button/drag state BEFORE ReleaseCapture(),
            // because ReleaseCapture() synchronously dispatches WM_CAPTURECHANGED.
            let action = STATE.with(|slot| {
                let mut slot = slot.borrow_mut();
                let state = slot.as_mut()?;
                let pressed = std::mem::replace(&mut state.pressed, HitTarget::None);
                let drag = state.drag.take();
                let hit = hit_test_buttons(x, y, state.layout.pill_w, state.layout.pill_h, state.scale, state.busy && !state.recording);
                state.hover = hit;
                let edit = state.edit;
                Some((pressed, hit, drag.is_some_and(|d| d.moved), edit))
            });
            unsafe { let _ = ReleaseCapture(); }
            if let Some((pressed, hit, dragged, edit)) = action {
                let _ = paint_layered_pill();
                match pressed {
                    HitTarget::Mic if hit == HitTarget::Mic => toggle_mic(hwnd),
                    HitTarget::Cancel if hit == HitTarget::Cancel => {
                        let _ = send_event(hwnd, Event::Cancel);
                    }
                    HitTarget::None if !dragged => unsafe {
                        let _ = SetFocus(Some(edit));
                    },
                    _ => {}
                }
                if pressed != HitTarget::None {
                    unsafe { let _ = SetFocus(Some(edit)); }
                }
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            let repaint = STATE.with(|slot| {
                let mut slot = slot.borrow_mut();
                let Some(state) = slot.as_mut() else { return false };
                state.drag = None;
                let was_pressed = state.pressed != HitTarget::None;
                state.pressed = HitTarget::None;
                was_pressed
            });
            if repaint {
                let _ = paint_layered_pill();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if let Err(e) = tray_menu(hwnd) {
                eprintln!("托盘菜单不可用：{e:#}");
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match w.0 & 0xffff {
                ID_MIC => toggle_mic(hwnd),
                ID_CANCEL => {
                    let _ = send_event(hwnd, Event::Cancel);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_WAKE => {
            poll_commands(hwnd);
            LRESULT(0)
        }
        WM_SHOW_PILL => {
            show_pill(hwnd);
            LRESULT(0)
        }
        WM_TIMER if w.0 == TIMER => {
            poll_commands(hwnd);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let dpi = (w.0 & 0xffff) as u32;
            if dpi > 0 {
                let scale = dpi as f32 / 96.0;
                let suggested = unsafe { &*(l.0 as *const RECT) };
                let monitor = unsafe { MonitorFromRect(suggested, MONITOR_DEFAULTTONEAREST) };
                let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
                    if let Err(e) = apply_dpi(scale, info.rcMonitor, info.rcWork) {
                        eprintln!("无法适配悬浮窗 DPI：{e:#}");
                    }
                } else {
                    eprintln!("无法查询悬浮窗目标显示器");
                }
            }
            LRESULT(0)
        }
        WM_TRAY => {
            match l.0 as u32 & 0xffff {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => show_pill(hwnd),
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    if let Err(e) = tray_menu(hwnd) {
                        eprintln!("托盘菜单不可用：{e:#}");
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            hide_pill(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => {
            let taskbar_recreated = msg != 0
                && STATE.with_borrow(|slot| slot.as_ref().is_some_and(|s| s.taskbar_created_msg == msg));
            if taskbar_recreated {
                restore_tray_icon(hwnd);
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
    }
}

extern "system" fn editor_host_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| editor_host_proc_inner(hwnd, msg, w, l)))
        .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, w, l) })
}

fn editor_host_proc_inner(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = w.0 & 0xffff;
            let code = ((w.0 >> 16) & 0xffff) as u32;
            if id == ID_INPUT && code == EN_CHANGE {
                sync_layout();
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
            let brush = STATE.with_borrow(|slot| slot.as_ref().map(|s| s.bg_brush).unwrap_or_default());
            unsafe {
                let dc = HDC(w.0 as *mut c_void);
                let _ = SetTextColor(dc, rgb(TEXT_RGB));
                let _ = SetBkColor(dc, rgb(PILL_BG_RGB));
                let _ = SetBkMode(dc, OPAQUE);
                LRESULT(brush.0 as isize)
            }
        }
        WM_ERASEBKGND => {
            let brush = STATE.with_borrow(|slot| slot.as_ref().map(|s| s.bg_brush).unwrap_or_default());
            if !brush.is_invalid() {
                unsafe {
                    let mut rc = RECT::default();
                    if GetClientRect(hwnd, &mut rc).is_ok() {
                        let _ = FillRect(HDC(w.0 as *mut c_void), &rc, brush);
                        return LRESULT(1);
                    }
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_CLOSE => {
            if let Some(pill) = STATE.with_borrow(|slot| slot.as_ref().map(|s| s.hwnd)) {
                hide_pill(pill);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

extern "system" fn edit_subclass_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| edit_subclass_proc_inner(hwnd, msg, w, l)))
        .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, w, l) })
}

fn edit_subclass_proc_inner(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let old_proc = STATE.with_borrow(|slot| slot.as_ref().and_then(|s| s.old_edit_proc));
    let call_old = || unsafe {
        match old_proc {
            Some(prev) => CallWindowProcW(Some(prev), hwnd, msg, w, l),
            None => DefWindowProcW(hwnd, msg, w, l),
        }
    };
    match msg {
        WM_PAINT => {
            let res = call_old();
            let empty = unsafe { GetWindowTextLengthW(hwnd) == 0 } && ime_composition_bytes(hwnd) == 0;
            if empty {
                let info = STATE.with_borrow(|slot| {
                    slot.as_ref().map(|s| {
                        (
                            s.font,
                            s.scale,
                            s.recording,
                            display_placeholder(&s.status_text).to_string(),
                        )
                    })
                });
                if let Some((font, scale, recording, text)) = info {
                    unsafe {
                        let _ = HideCaret(Some(hwnd));
                        let dc = GetDC(Some(hwnd));
                        if !dc.is_invalid() {
                            let mut rc = RECT::default();
                            if GetClientRect(hwnd, &mut rc).is_ok() {
                                let pad_x = px(1, scale).max(1);
                                rc.left += pad_x;
                                rc.right = (rc.right - pad_x).max(rc.left);
                                let old_font = SelectObject(dc, font.into());
                                let _ = SetBkMode(dc, TRANSPARENT);
                                let _ = SetTextColor(dc, rgb(if recording { PLACEHOLDER_REC_RGB } else { PLACEHOLDER_RGB }));
                                let mut wide: Vec<u16> = text.encode_utf16().collect();
                                let _ = DrawTextW(
                                    dc,
                                    &mut wide,
                                    &mut rc,
                                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                                );
                                let _ = SelectObject(dc, old_font);
                            }
                            let _ = ReleaseDC(Some(hwnd), dc);
                        }
                        let _ = ShowCaret(Some(hwnd));
                    }
                }
            }
            res
        }
        WM_SETTEXT | EM_REPLACESEL | WM_PASTE | WM_CUT | WM_CLEAR | WM_UNDO | WM_IME_COMPOSITION | WM_IME_ENDCOMPOSITION => {
            let res = call_old();
            sync_layout();
            res
        }
        WM_SETFOCUS | WM_KILLFOCUS | WM_IME_STARTCOMPOSITION => {
            let res = call_old();
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
            res
        }
        _ => call_old(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::StationsAndDesktops::*;

    fn next_floating_event(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Ev>) -> Event {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match rx.try_recv() {
                Ok(Ev::Floating(event)) => return event,
                Ok(_) | Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => panic!("悬浮窗事件通道意外关闭"),
            }
            assert!(std::time::Instant::now() < deadline, "等待悬浮窗事件超时");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn process_state(hwnd: HWND) {
        unsafe {
            let _ = SendMessageW(hwnd, WM_TIMER, Some(WPARAM(TIMER)), Some(LPARAM(0)));
        }
    }

    #[test]
    fn size_scales_from_the_reference_dip_layout_and_expands_for_wrapped_lines() {
        let one = compute_layout(1.0, 19, 1, false);
        assert_eq!((one.pill_w, one.pill_h), (240, 36));
        assert_eq!(one.edit_x, 16);
        assert_eq!(one.edit_w, 240 - 16 - 36);

        let one_scaled = compute_layout(1.5, 29, 1, false);
        assert_eq!((one_scaled.pill_w, one_scaled.pill_h), (360, 54));

        let two = compute_layout(1.0, 19, 2, false);
        assert!(two.pill_h > one.pill_h, "{two:?} vs {one:?}");
        assert!(two.edit_h >= 38, "{two:?}");

        let capped = compute_layout(1.0, 19, 12, false);
        let max_lines = compute_layout(1.0, 19, MAX_VISIBLE_LINES, false);
        assert_eq!(capped.pill_h, max_lines.pill_h);
        assert_eq!(capped.visible_lines, MAX_VISIBLE_LINES);

        let busy = compute_layout(1.0, 19, 1, true);
        assert!(busy.edit_w < one.edit_w);
    }

    #[test]
    fn preview_offsets_pill_and_clamps_to_work_area() {
        let monitor = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let work = RECT { left: 0, top: 40, right: 1920, bottom: 1040 };
        let normal = pill_placement(monitor, work, 1.0, PILL_HEIGHT, false);
        let preview = pill_placement(monitor, work, 1.0, PILL_HEIGHT, true);
        assert_eq!(normal.pill_x, 840);
        assert_eq!(preview.pill_x - normal.pill_x, px(PREVIEW_OFFSET, 1.0));
        assert!(preview.pill_y >= work.top);
        assert!(preview.pill_y + PILL_HEIGHT <= work.bottom);

        let narrow_work = RECT { left: 100, top: 0, right: 500, bottom: 600 };
        let clamped = pill_placement(monitor, narrow_work, 1.0, PILL_HEIGHT, true);
        assert_eq!(clamped.pill_x, narrow_work.right - PILL_WIDTH);

        let scaled = pill_placement(monitor, work, 1.5, px(PILL_HEIGHT, 1.5), true);
        let scaled_normal = pill_placement(monitor, work, 1.5, px(PILL_HEIGHT, 1.5), false);
        assert_eq!(scaled.pill_x - scaled_normal.pill_x, px(PREVIEW_OFFSET, 1.5));
    }

    #[test]
    fn enter_uses_live_ime_context_and_allows_shift_enter_newline() {
        assert!(should_submit_enter(true, false, 0, false, true));
        assert!(!should_submit_enter(true, true, 0, false, true));
        assert!(!should_submit_enter(true, false, 12, false, true));
        assert!(!should_submit_enter(true, false, -1, false, true));
        assert!(!should_submit_enter(true, false, 0, true, true));
        assert!(!should_submit_enter(true, false, 0, false, false));
    }

    #[test]
    fn placeholder_strips_ready_prefix_and_keeps_active_status() {
        assert_eq!(display_placeholder("就绪 · 输入任务或说话"), "输入任务或说话");
        assert_eq!(display_placeholder("就绪 · 输入任务"), "输入任务");
        assert_eq!(display_placeholder("正在录音"), "正在录音");
        assert_eq!(display_placeholder(""), DEFAULT_PLACEHOLDER);
    }

    #[test]
    fn custom_tray_icon_and_tip_formatting_work() {
        let icon = create_tray_icon().expect("custom tray icon should be created");
        assert!(!icon.is_invalid());
        unsafe {
            let mut info = ICONINFO::default();
            GetIconInfo(icon, &mut info).unwrap();
            assert!(info.fIcon.as_bool());
            if !info.hbmColor.is_invalid() {
                let _ = DeleteObject(info.hbmColor.into());
            }
            if !info.hbmMask.is_invalid() {
                let _ = DeleteObject(info.hbmMask.into());
            }
            let _ = DestroyIcon(icon);
        }
        assert!(format_tray_tip("").starts_with("fish-skydive · "));
        assert_eq!(format_tray_tip("就绪"), "fish-skydive · 就绪");
        let mut buf = [0u16; 128];
        write_tray_tip(&mut buf, &"测".repeat(200));
        assert_eq!(buf[127], 0, "tooltip buffer must remain NUL-terminated");
    }

    #[test]
    fn hit_testing_distinguishes_mic_cancel_and_body() {
        let (w, h, s) = (240, 36, 1.0);
        let (mx, my) = icon_center(w, h, s, HitTarget::Mic);
        let (cx, cy) = icon_center(w, h, s, HitTarget::Cancel);
        assert_eq!(hit_test_buttons(mx as i32, my as i32, w, h, s, false), HitTarget::Mic);
        assert_eq!(hit_test_buttons(cx as i32, cy as i32, w, h, s, false), HitTarget::None);
        assert_eq!(hit_test_buttons(cx as i32, cy as i32, w, h, s, true), HitTarget::Cancel);
        assert_eq!(hit_test_buttons(40, 18, w, h, s, true), HitTarget::None);
    }

    #[test]
    fn renders_anti_aliased_capsule_and_outlined_mic() {
        assert_eq!(PILL_BG_RGB, (24, 35, 50), "the pill uses the dark status-bar surface");
        assert_eq!(TEXT_RGB, (242, 246, 252), "input text stays bright on the dark surface");
        assert_eq!(PLACEHOLDER_RGB, (185, 199, 219), "placeholder text keeps readable contrast");
        let mut renderer = Renderer::new().unwrap();
        let spec = RenderSpec {
            width: 240,
            height: 36,
            scale: 1.0,
            mic_mode: MicMode::Toggle,
            recording: false,
            show_cancel: false,
            hover: HitTarget::None,
            pressed: HitTarget::None,
        };
        let px_bytes = renderer.render(spec).unwrap().pixels(spec.width, spec.height);
        let at = |x: i32, y: i32| -> [u8; 4] {
            let idx = ((y * spec.width + x) * 4) as usize;
            [px_bytes[idx], px_bytes[idx + 1], px_bytes[idx + 2], px_bytes[idx + 3]]
        };
        assert_eq!(at(0, 0)[3], 0, "rounded corner outside must be transparent");
        assert_eq!(at(100, 18), [50, 35, 24, 255], "interior fill matches the dark status-bar surface");
        let (mx, my) = icon_center(spec.width, spec.height, spec.scale, HitTarget::Mic);
        assert_eq!(
            at(mx as i32, my as i32 - 3),
            [50, 35, 24, 255],
            "mic capsule interior is hollow (outlined icon, not solid dark circle)"
        );
        let mut dark_mic_pixels = 0;
        for y in (my as i32 - 9)..=(my as i32 + 9) {
            for x in (mx as i32 - 8)..=(mx as i32 + 8) {
                let c = at(x, y);
                if c[3] == 255 && c != [50, 35, 24, 255] {
                    dark_mic_pixels += 1;
                }
            }
        }
        assert!(dark_mic_pixels > 20 && dark_mic_pixels < 180, "expected crisp outlined mic stroke pixels, got {dark_mic_pixels}");

        if let Ok(dir) = std::env::var("FISH_SKYDIVE_PICTURES") {
            let cases: [(&str, RenderSpec, &str, (u8, u8, u8), i32); 5] = [
                ("pill-idle-1x", RenderSpec { ..spec }, "Control computer", PLACEHOLDER_RGB, 1),
                ("pill-zh-1x", RenderSpec { ..spec }, "输入任务或说话", PLACEHOLDER_RGB, 1),
                ("pill-idle-2x", RenderSpec { width: 480, height: 72, scale: 2.0, ..spec }, "输入任务或说话", PLACEHOLDER_RGB, 1),
                ("pill-wrap-1x", RenderSpec { height: 56, ..spec }, "帮我打开记事本并写一段关于春天的小诗", TEXT_RGB, 2),
                ("pill-busy-1x", RenderSpec { show_cancel: true, hover: HitTarget::Cancel, ..spec }, "正在思考", PLACEHOLDER_RGB, 1),
            ];
            for (name, c, sample, text_rgb, lines) in cases {
                let raw = renderer.render(c).unwrap().pixels(c.width, c.height);
                let (font, line_h) = create_ui_font(c.scale).unwrap();
                let layout = compute_layout(c.scale, line_h, lines, c.show_cancel);
                let dib = Dib::new(layout.edit_w, layout.edit_h).unwrap();
                unsafe {
                    let bg = CreateSolidBrush(rgb(PILL_BG_RGB));
                    let full = RECT { left: 0, top: 0, right: layout.edit_w, bottom: layout.edit_h };
                    let _ = FillRect(dib.dc, &full, bg);
                    let _ = DeleteObject(bg.into());
                    let old_font = SelectObject(dib.dc, font.into());
                    let _ = SetBkMode(dib.dc, TRANSPARENT);
                    let _ = SetTextColor(dib.dc, rgb(text_rgb));
                    let pad_x = px(1, c.scale).max(1);
                    let mut rc = RECT { left: pad_x, top: 0, right: layout.edit_w - pad_x, bottom: layout.edit_h };
                    let mut wide: Vec<u16> = sample.encode_utf16().collect();
                    let flags = if lines == 1 {
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX
                    } else {
                        DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL
                    };
                    let _ = DrawTextW(dib.dc, &mut wide, &mut rc, flags);
                    let _ = SelectObject(dib.dc, old_font);
                    let _ = DeleteObject(font.into());
                }
                let text_px = dib.pixels(layout.edit_w, layout.edit_h);
                let pad = 24i32;
                let (ow, oh) = ((c.width + pad * 2) as usize, (c.height + pad * 2) as usize);
                let mut canvas = vec![0u8; ow * oh * 4];
                for p in canvas.chunks_exact_mut(4) {
                    p.copy_from_slice(&[14, 14, 17, 255]);
                }
                for y in 0..c.height {
                    for x in 0..c.width {
                        let s_idx = ((y * c.width + x) * 4) as usize;
                        let d_idx = ((y + pad) as usize * ow + (x + pad) as usize) * 4;
                        let a = raw[s_idx + 3] as u32;
                        let inv = 255 - a;
                        canvas[d_idx] = (raw[s_idx + 2] as u32 + 14 * inv / 255).min(255) as u8;
                        canvas[d_idx + 1] = (raw[s_idx + 1] as u32 + 14 * inv / 255).min(255) as u8;
                        canvas[d_idx + 2] = (raw[s_idx] as u32 + 17 * inv / 255).min(255) as u8;
                        canvas[d_idx + 3] = 255;
                    }
                }
                for y in 0..layout.edit_h {
                    for x in 0..layout.edit_w {
                        let tx = layout.edit_x + x;
                        let ty = layout.edit_y + y;
                        if tx >= 0 && tx < c.width && ty >= 0 && ty < c.height {
                            let s_idx = ((y * layout.edit_w + x) * 4) as usize;
                            let d_idx = ((ty + pad) as usize * ow + (tx + pad) as usize) * 4;
                            canvas[d_idx] = text_px[s_idx + 2];
                            canvas[d_idx + 1] = text_px[s_idx + 1];
                            canvas[d_idx + 2] = text_px[s_idx];
                            canvas[d_idx + 3] = 255;
                        }
                    }
                }
                image::save_buffer(format!("{dir}/{name}.png"), &canvas, ow as u32, oh as u32, image::ColorType::Rgba8).unwrap();
            }
        }
    }

    #[test]
    fn preview_state_updates_and_auto_wrap_work_on_a_private_desktop() {
        std::thread::spawn(|| unsafe {
            let desktop = CreateDesktopW(
                w!("fish-skydive-preview-message-loop-test"),
                None,
                None,
                DESKTOP_CONTROL_FLAGS(0),
                GENERIC_ALL.0,
                None,
            )
            .unwrap();
            SetThreadDesktop(desktop).unwrap();
            let desktop_value = desktop.0 as usize;
            let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let (commands, command_rx) = channel();
            let (ready_tx, ready_rx) = channel();
            let (test_ready_tx, test_ready_rx) = channel();
            let ui_thread = std::thread::spawn(move || {
                SetThreadDesktop(HDESK(desktop_value as *mut c_void)).unwrap();
                let pill = Pill::new(events, command_rx, MicMode::Toggle, true, crate::tray_windows::UiContext::default()).unwrap();
                run_message_loop(pill, ready_tx, Some(test_ready_tx));
            });
            let handles = test_ready_rx.recv().unwrap();
            assert!(ready_rx.recv().unwrap().is_ok());
            let pill = HWND(handles.pill as *mut c_void);
            let edit_host = HWND(handles.edit_host as *mut c_void);
            let edit = HWND(handles.edit as *mut c_void);
            let handle = Handle::new(commands.clone(), Arc::new(AtomicUsize::new(handles.pill)));
            let mut preview = Preview::default();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                preview.start(&handle);
                process_state(pill);

                let edit_style = GetWindowLongW(edit, GWL_STYLE) as u32;
                assert_ne!(edit_style & ES_MULTILINE as u32, 0, "input must be multiline for auto-wrap");
                assert_eq!(edit_style & ES_AUTOHSCROLL as u32, 0, "auto-hscroll must be disabled so text wraps");

                let mut base_rect = RECT::default();
                GetWindowRect(pill, &mut base_rect).unwrap();
                assert_eq!(base_rect.right - base_rect.left, px(PILL_WIDTH, handles.scale));
                assert_eq!(base_rect.bottom - base_rect.top, px(PILL_HEIGHT, handles.scale));

                let long_task = "这是一段足够长会自动换行的中文任务描述，用来验证悬浮输入胶囊会随着行数自动增高并完整显示";
                let wide_task: Vec<u16> = long_task.encode_utf16().chain(std::iter::once(0)).collect();
                SetWindowTextW(edit, PCWSTR(wide_task.as_ptr())).unwrap();
                let lines = SendMessageW(edit, EM_GETLINECOUNT, Some(WPARAM(0)), Some(LPARAM(0))).0 as i32;
                assert!(lines >= 2, "long text should auto-wrap into multiple lines, got {lines}");

                let mut expanded_rect = RECT::default();
                GetWindowRect(pill, &mut expanded_rect).unwrap();
                assert!(
                    expanded_rect.bottom - expanded_rect.top > base_rect.bottom - base_rect.top,
                    "pill should grow vertically on wrap: {expanded_rect:?} vs {base_rect:?}"
                );
                let mut host_rect = RECT::default();
                GetWindowRect(edit_host, &mut host_rect).unwrap();
                assert!(host_rect.left >= expanded_rect.left && host_rect.right <= expanded_rect.right);
                assert!(host_rect.top >= expanded_rect.top && host_rect.bottom <= expanded_rect.bottom);

                PostMessageW(Some(edit), WM_KEYDOWN, WPARAM(VK_RETURN.0 as usize), LPARAM(0)).unwrap();
                let Event::Submit(text) = next_floating_event(&mut rx) else { panic!("Enter 未提交文字") };
                assert_eq!(text, long_task);
                assert!(preview.handle_event(&handle, Event::Submit(text)));
                process_state(pill);
                assert_eq!(GetWindowTextLengthW(edit), 0);

                let mut shrunk_rect = RECT::default();
                GetWindowRect(pill, &mut shrunk_rect).unwrap();
                assert_eq!(shrunk_rect.bottom - shrunk_rect.top, base_rect.bottom - base_rect.top);

                let _ = SendMessageW(pill, WM_COMMAND, Some(WPARAM(ID_CANCEL)), Some(LPARAM(0)));
                assert!(matches!(next_floating_event(&mut rx), Event::Cancel));
                assert!(preview.handle_event(&handle, Event::Cancel));
                process_state(pill);

                // Verify REAL mouse click (WM_LBUTTONDOWN -> SetCapture -> WM_LBUTTONUP -> ReleaseCapture)
                // hits the mic button even though ReleaseCapture synchronously sends WM_CAPTURECHANGED.
                let (mx, my) = icon_center(px(PILL_WIDTH, handles.scale), px(PILL_HEIGHT, handles.scale), handles.scale, HitTarget::Mic);
                let mic_lp = LPARAM(((my.round() as isize) << 16) | (mx.round() as isize & 0xffff));
                let _ = SendMessageW(pill, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(mic_lp));
                let _ = SendMessageW(pill, WM_LBUTTONUP, Some(WPARAM(0)), Some(mic_lp));
                assert!(matches!(next_floating_event(&mut rx), Event::ToggleMic));
                assert!(preview.handle_event(&handle, Event::ToggleMic));
                process_state(pill);

                let _ = SendMessageW(pill, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(mic_lp));
                let _ = SendMessageW(pill, WM_LBUTTONUP, Some(WPARAM(0)), Some(mic_lp));
                assert!(matches!(next_floating_event(&mut rx), Event::ToggleMic));
                assert!(preview.handle_event(&handle, Event::ToggleMic));
                process_state(pill);

                // Verify real mouse click on cancel button while busy.
                handle.set_state("执行中".into(), false, true);
                process_state(pill);
                let (cx, cy) = icon_center(px(PILL_WIDTH, handles.scale), px(PILL_HEIGHT, handles.scale), handles.scale, HitTarget::Cancel);
                let cancel_lp = LPARAM(((cy.round() as isize) << 16) | (cx.round() as isize & 0xffff));
                let _ = SendMessageW(pill, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(cancel_lp));
                let _ = SendMessageW(pill, WM_LBUTTONUP, Some(WPARAM(0)), Some(cancel_lp));
                assert!(matches!(next_floating_event(&mut rx), Event::Cancel));
                assert!(preview.handle_event(&handle, Event::Cancel));
                process_state(pill);

                let pill_ex = GetWindowLongW(pill, GWL_EXSTYLE) as u32;
                assert_ne!(pill_ex & WS_EX_LAYERED.0, 0);
                assert_ne!(pill_ex & WS_EX_TOPMOST.0, 0);
                assert_ne!(pill_ex & WS_EX_TOOLWINDOW.0, 0);
                assert_eq!(pill_ex & WS_EX_NOACTIVATE.0, 0);
                let host_ex = GetWindowLongW(edit_host, GWL_EXSTYLE) as u32;
                assert_ne!(host_ex & WS_EX_TOPMOST.0, 0);
                assert_ne!(host_ex & WS_EX_TOOLWINDOW.0, 0);
                assert_eq!(host_ex & WS_EX_NOACTIVATE.0, 0, "the editor must accept keyboard focus");
            }));
            let _ = commands.send(Command::Quit);
            let _ = SendMessageW(pill, WM_TIMER, Some(WPARAM(TIMER)), Some(LPARAM(0)));
            ui_thread.join().unwrap();
            result.unwrap();
        })
        .join()
        .unwrap();
    }
}
