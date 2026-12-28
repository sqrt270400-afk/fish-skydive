//! True Win32 background window enumeration, offscreen PrintWindow capture,
//! child-control targeting (even on occluded/background windows), and focus-free input.
use crate::frame::Frame;
use crate::keys::Combo;
use std::collections::{BTreeMap, HashSet};
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::{
    GetProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Controls::{
    EM_CHARFROMPOS, EM_GETLIMITTEXT, EM_GETPASSWORDCHAR, EM_GETSEL, EM_REPLACESEL, EM_SETSEL,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(hwnd: isize, hdc: isize, flags: u32) -> i32;
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmGetWindowAttribute(hwnd: isize, dw_attribute: u32, pv_attribute: *mut u32, cb_attribute: u32) -> i32;
}

const PW_RENDERFULLCONTENT: u32 = 2;
const DWMWA_CLOAKED: u32 = 14;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinInfo {
    /// Short model-friendly handle for this snapshot: "W1", "W2", ...
    pub id: String,
    pub hwnd: usize,
    pub pid: u32,
    pub process: String,
    pub class: String,
    pub title: String,
    /// Desktop bounding rect `[left, top, right, bottom]`.
    pub rect: [i32; 4],
    pub foreground: bool,
    pub minimized: bool,
    pub has_edit: bool,
}

/// Serialize writes to the same window across both background input paths.
pub(crate) fn window_lock(root: usize) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<BTreeMap<usize, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut guard = map.lock().unwrap();
    if guard.len() > 128 {
        guard.retain(|_, l| Arc::strong_count(l) > 1);
    }
    guard.entry(root).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

fn win_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize]).trim().to_string()
}

fn win_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 257];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn proc_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let (mut buf, mut n) = ([0u16; 260], 260u32);
        let ok =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..n as usize]);
        full.rsplit('\\').next().unwrap_or(&full).to_string()
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    let hr = unsafe { DwmGetWindowAttribute(hwnd.0 as isize, DWMWA_CLOAKED, &mut cloaked, size_of::<u32>() as u32) };
    hr == 0 && cloaked != 0
}

fn is_edit_class(class: &str) -> bool {
    // Only controls implementing the Win32 Unicode edit/selection contract.
    matches!(
        class.to_ascii_lowercase().as_str(),
        "edit" | "richedit20w" | "richedit50w" | "richedit60w" | "richeditd2d" | "richeditd2dpt"
    )
}

/// Enumerate all real user windows (both foreground AND occluded/background windows), excluding fish-skydive's own windows.
pub fn list_windows() -> Vec<WinInfo> {
    collect_windows(None)
}

fn collect_windows(launched_pid: Option<u32>) -> Vec<WinInfo> {
    struct Ctx {
        own_pid: u32,
        launched_pid: Option<u32>,
        fg: usize,
        out: Vec<WinInfo>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        unsafe {
            if let Some(pid) = ctx.launched_pid
                && (window_pid(hwnd) != Some(pid) || GetWindow(hwnd, GW_OWNER).is_ok())
            {
                return BOOL(1);
            }
            if !IsWindowVisible(hwnd).as_bool() || is_cloaked(hwnd) {
                return BOOL(1);
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if ex & WS_EX_TOOLWINDOW.0 != 0 {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.own_pid {
                return BOOL(1);
            }
            let title = win_text(hwnd);
            if title.is_empty() {
                return BOOL(1);
            }
            let class = win_class(hwnd);
            if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
                return BOOL(1);
            }
            let minimized = IsIconic(hwnd).as_bool();
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_err() {
                return BOOL(1);
            }
            if !minimized && (r.right - r.left < 80 || r.bottom - r.top < 50) {
                return BOOL(1);
            }
            let process = proc_name(pid);
            let has_edit = find_edit_child(hwnd).is_some();
            let idx = ctx.out.len() + 1;
            ctx.out.push(WinInfo {
                id: format!("W{idx}"),
                hwnd: hwnd.0 as usize,
                pid,
                process,
                class,
                title,
                rect: [r.left, r.top, r.right, r.bottom],
                foreground: hwnd.0 as usize == ctx.fg,
                minimized,
                has_edit,
            });
            BOOL(if ctx.launched_pid.is_none() && ctx.out.len() >= 20 { 0 } else { 1 })
        }
    }

    let fg = unsafe { GetForegroundWindow().0 as usize };
    let mut ctx = Ctx { own_pid: std::process::id(), launched_pid, fg, out: Vec::new() };
    unsafe {
        if EnumWindows(Some(enum_proc), LPARAM((&raw mut ctx) as isize)).is_err() && launched_pid.is_some() {
            return Vec::new(); // a partial launch enumeration cannot establish uniqueness
        }
    }
    ctx.out
}

/// Format open windows concisely (without raw 1920x1080 pixel rects that confuse scaled screenshot coordinates).
pub fn format_window_list(wins: &[WinInfo]) -> String {
    if wins.is_empty() {
        return String::new();
    }
    let mut s = String::from("\nOpen Windows (use ID like W1 in background_windows):");
    for w in wins.iter().take(10) {
        let state = if w.foreground {
            "fg"
        } else if w.minimized {
            "min"
        } else {
            "bg"
        };
        let edit = if w.has_edit { ",edit" } else { "" };
        let title: String = w.title.chars().take(32).collect();
        s += &format!("\n- [{}] {} {:?} ({state}{edit})", w.id, w.process, title);
    }
    s
}

/// A snapshot ID is only a label. Validate the bound identity again in the worker.
pub fn matches_target(raw: usize, pid: u32, class: &str) -> bool {
    let hwnd = HWND(raw as _);
    is_root(hwnd) && window_pid(hwnd) == Some(pid) && !class.is_empty() && win_class(hwnd) == class
}

fn unique_window(snapshot: &[WinInfo], predicate: impl Fn(&WinInfo) -> bool) -> Result<WinInfo, &'static str> {
    let mut found = snapshot.iter().filter(|w| predicate(w));
    let first = found.next().ok_or("当前快照中没有匹配的窗口")?;
    if found.next().is_some() {
        return Err("匹配到多个窗口，请指定快照中的窗口编号");
    }
    Ok(first.clone())
}

/// Resolve strictly against the snapshot that was used to plan this task. A stale
/// ID, handle, or app alias is never reinterpreted as words in another title.
pub fn select_target(selector: &str, snapshot: &[WinInfo]) -> Result<WinInfo, &'static str> {
    let q = selector.trim().to_lowercase();
    if q.is_empty() || q.starts_with("new:") || q.starts_with("新建:") {
        return Err("需要已有窗口选择器");
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    if q.strip_prefix('w').is_some_and(digits) || snapshot.iter().any(|w| w.id.eq_ignore_ascii_case(&q)) {
        return unique_window(snapshot, |w| w.id.eq_ignore_ascii_case(&q));
    }
    if q.starts_with("0x") || digits(&q) {
        let value = match q.strip_prefix("0x") {
            Some(hex) if hex.bytes().all(|b| b.is_ascii_hexdigit()) => usize::from_str_radix(hex, 16),
            _ => q.parse(),
        }
        .map_err(|_| "无效的窗口句柄")?;
        return unique_window(snapshot, |w| value != 0 && w.hwnd == value);
    }
    let alias = match q.as_str() {
        // Calculator's visible process differs from its launcher. Explicit
        // executable selectors must still match exactly the supplied basename.
        "计算器" | "calc" | "calculator" => Some("calculatorapp.exe"),
        "谷歌浏览器" | "谷歌" | "chrome" => Some("chrome.exe"),
        "浏览器" | "edge" | "微软浏览器" => Some("msedge.exe"),
        "资源管理器" | "文件资源管理器" | "文件夹" => Some("explorer.exe"),
        "vscode" | "code" => Some("code.exe"),
        q if q.ends_with(".exe") => Some(q),
        _ => crate::fast_launch::direct_builtin(&q),
    };
    if let Some(exe) = alias {
        return unique_window(snapshot, |w| w.process.eq_ignore_ascii_case(exe));
    }
    unique_window(snapshot, |w| w.title.to_lowercase().contains(&q) || w.process.to_lowercase().contains(&q))
}

/// Parse `"浏览器:https://..."` / `"edge:https://..."` / `"chrome:https://..."` / `"https://..."` into `(browser_exe, url)`.
fn parse_new_browser_url(spec: &str) -> Option<(&'static str, String)> {
    let s = spec.trim();
    if s.starts_with("http://") || s.starts_with("https://") {
        return Some(("msedge.exe", s.to_string()));
    }
    for (prefix, exe) in [
        ("浏览器:", "msedge.exe"),
        ("edge:", "msedge.exe"),
        ("微软浏览器:", "msedge.exe"),
        ("chrome:", "chrome.exe"),
        ("谷歌:", "chrome.exe"),
        ("谷歌浏览器:", "chrome.exe"),
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let url = rest.trim();
            let final_url = if url.is_empty() {
                "about:blank".to_string()
            } else if url.starts_with("http://") || url.starts_with("https://") {
                url.to_string()
            } else {
                format!("https://{url}")
            };
            return Some((exe, final_url));
        }
    }
    match s.to_lowercase().as_str() {
        "浏览器" | "edge" | "微软浏览器" => Some(("msedge.exe", "about:blank".into())),
        "chrome" | "谷歌" | "谷歌浏览器" => Some(("chrome.exe", "about:blank".into())),
        _ => None,
    }
}

// The model's visible-window list is capped and excludes hidden windows. Neither
// a reordered window nor one that just became visible counts as newly created.
fn all_handles() -> Result<HashSet<usize>, &'static str> {
    unsafe extern "system" fn collect(hwnd: HWND, param: LPARAM) -> BOOL {
        let handles = unsafe { &mut *(param.0 as *mut HashSet<usize>) };
        handles.insert(hwnd.0 as usize);
        BOOL(1)
    }
    let mut handles = HashSet::new();
    unsafe { EnumWindows(Some(collect), LPARAM((&raw mut handles) as isize)) }.map_err(|_| "启动前无法枚举窗口")?;
    Ok(handles)
}

fn new_window(windows: &[WinInfo], before: &HashSet<usize>, pid: u32, exe: &str) -> Option<WinInfo> {
    unique_window(windows, |w| {
        pid != 0 && w.pid == pid && w.process.eq_ignore_ascii_case(exe) && !before.contains(&w.hwnd)
    })
    .ok()
}

/// Worker-only: ask Shell to open the existing, resolved application without
/// activation. A URL handler, shortcut or single-instance hand-off with no
/// provable new process/window must never fall back to an existing editor.
pub fn launch_target(app: &str) -> Result<WinInfo, &'static str> {
    use crate::fast_launch::{Target, resolve_app};
    let app = app.trim();
    if app.is_empty() || app.contains('"') || app.contains(char::is_control) {
        return Err("无效的后台启动目标");
    }
    let (path, args) = if let Some((browser, url)) = parse_new_browser_url(app) {
        (browser.into(), format!("--new-window \"{url}\""))
    } else {
        match resolve_app(app) {
            Some(Target::Shell(path)) => (path, String::new()),
            Some(Target::ShellArgs { exe, args }) => (exe, args),
            _ => return Err("找不到可直接启动的应用"),
        }
    };
    let exe = std::path::Path::new(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| s.to_ascii_lowercase().ends_with(".exe"))
        .ok_or("此启动方式无法核实目标进程，未启动")?;
    let file = HSTRING::from(path.as_str());
    let params = HSTRING::from(args.as_str());
    let mut launch = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("open"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: if args.is_empty() { PCWSTR::null() } else { PCWSTR(params.as_ptr()) },
        nShow: SW_SHOWNOACTIVATE.0,
        ..Default::default()
    };
    let before = all_handles()?;
    unsafe { ShellExecuteExW(&mut launch) }.map_err(|_| "后台启动失败")?;
    let process = launch.hProcess;
    if process.is_invalid() {
        return Err("待核实：系统没有返回新启动的进程");
    }
    // Retain the process object through verification; closing this handle does
    // not terminate the application when the worker exits.
    let _process = unsafe { OwnedHandle::from_raw_handle(process.0) };
    let pid = unsafe { GetProcessId(process) };
    if pid == 0 {
        return Err("待核实：无法识别新启动的进程");
    }
    let deadline = Instant::now() + Duration::from_millis(2400);
    let mut previous = None;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(60));
        let candidate = new_window(&collect_windows(Some(pid)), &before, pid, exe);
        if let Some(w) = &candidate
            && previous == Some(w.hwnd)
            && matches_target(w.hwnd, pid, &w.class)
        {
            if w.foreground {
                return Err("待核实：应用自行激活，已停止后续操作");
            }
            return Ok(w.clone());
        }
        previous = candidate.map(|w| w.hwnd);
    }
    Err("待核实：没有找到唯一的新进程窗口，未操作旧窗口")
}

fn window_pid(hwnd: HWND) -> Option<u32> {
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (thread != 0 && pid != 0).then_some(pid)
}

fn is_root(hwnd: HWND) -> bool {
    unsafe {
        !hwnd.0.is_null()
            && hwnd != HWND_BROADCAST
            && IsWindow(Some(hwnd)).as_bool()
            && GetAncestor(hwnd, GA_ROOT) == hwnd
            && GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_CHILD.0 == 0
    }
}

// Check the entire path, not IsWindowVisible: the root can be hidden or minimized.
fn usable_target(root: HWND, mut target: HWND) -> bool {
    let Some(pid) = window_pid(root) else { return false };
    for _ in 0..64 {
        unsafe {
            if window_pid(target) != Some(pid) || !IsWindowEnabled(target).as_bool() {
                return false;
            }
            if target == root {
                return is_root(root);
            }
            if GetWindowLongW(target, GWL_STYLE) as u32 & WS_VISIBLE.0 == 0 {
                return false;
            }
            let Ok(parent) = GetParent(target) else { return false };
            target = parent;
        }
    }
    false
}

/// Without a point, never guess which of several editors is the intended recipient.
pub fn find_edit_child(root: HWND) -> Option<HWND> {
    struct Found {
        root: HWND,
        edit: Option<HWND>,
        ambiguous: bool,
    }
    unsafe extern "system" fn enum_child(child: HWND, lparam: LPARAM) -> BOOL {
        let found = unsafe { &mut *(lparam.0 as *mut Found) };
        if is_edit_class(&win_class(child)) && usable_target(found.root, child) && found.edit.replace(child).is_some() {
            found.ambiguous = true;
            return BOOL(0);
        }
        BOOL(1)
    }
    if !is_root(root) || !unsafe { IsWindowEnabled(root).as_bool() } {
        return None;
    }
    let mut found = Found { root, edit: is_edit_class(&win_class(root)).then_some(root), ambiguous: false };
    unsafe {
        let _ = EnumChildWindows(Some(root), Some(enum_child), LPARAM((&raw mut found) as isize));
    }
    if found.ambiguous { None } else { found.edit }
}

/// Resolve the deepest visible child control of `root` at window-relative `(local_x, local_y)`
/// WITHOUT calling `WindowFromPoint` (works even when `root` is completely covered by other windows!).
/// Returns `(target_hwnd, child_client_xy, screen_xy)`.
pub fn find_target_child(
    root: HWND,
    local_xy: Option<(i32, i32)>,
    prefer_edit: bool,
) -> Option<(HWND, (i32, i32), (i32, i32))> {
    if !is_root(root) || !unsafe { IsWindowEnabled(root).as_bool() } {
        return None;
    }
    if prefer_edit && local_xy.is_none() {
        let target = find_edit_child(root)?;
        let mut client = RECT::default();
        unsafe { GetClientRect(target, &mut client).ok()? };
        if client.right <= 0 || client.bottom <= 0 {
            return None;
        }
        let (x, y) = (client.right / 2, client.bottom / 2);
        let mut screen = POINT { x, y };
        unsafe { ClientToScreen(target, &mut screen).as_bool().then_some(())? };
        return Some((target, (x, y), (screen.x, screen.y)));
    }
    let mut wr = RECT::default();
    unsafe { GetWindowRect(root, &mut wr).ok()? };
    let (width, height) = (wr.right.checked_sub(wr.left)?, wr.bottom.checked_sub(wr.top)?);
    let (x, y) = local_xy.unwrap_or((width / 2, height / 2));
    if !(0..width).contains(&x) || !(0..height).contains(&y) {
        return None;
    }
    let (sx, sy) = (wr.left + x, wr.top + y);
    // Descend in sibling Z order. A disabled/foreign control blocks a hit rather
    // than allowing it to pass through to an unrelated edit behind it.
    let mut target = root;
    for _ in 0..64 {
        let mut pt = POINT { x: sx, y: sy };
        let mut client = RECT::default();
        unsafe {
            ScreenToClient(target, &mut pt).as_bool().then_some(())?;
            GetClientRect(target, &mut client).ok()?;
            if !(0..client.right).contains(&pt.x) || !(0..client.bottom).contains(&pt.y) {
                return None;
            }
            let child = ChildWindowFromPointEx(target, pt, CWP_SKIPINVISIBLE);
            if child == target {
                if pt.x > i16::MAX as i32
                    || pt.y > i16::MAX as i32
                    || !usable_target(root, target)
                    || (prefer_edit && !is_edit_class(&win_class(target)))
                {
                    return None;
                }
                return Some((target, (pt.x, pt.y), (sx, sy)));
            }
            if child.0.is_null() {
                return None;
            }
            target = child;
        }
    }
    None
}

fn message_result(hwnd: HWND, msg: u32, w: usize, l: isize) -> Option<usize> {
    let mut result = 0;
    unsafe {
        // An in-process receiver can retain our buffer until its handler returns.
        // Don't release it on a cross-thread timeout. Across processes all our
        // pointer-bearing messages are below WM_USER and marshalled by Windows.
        if matches!(msg, WM_GETTEXT | EM_REPLACESEL) && window_pid(hwnd) == Some(std::process::id()) {
            return Some(SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l))).0 as usize);
        }
        let ok = SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(w),
            LPARAM(l),
            SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
            150,
            Some(&mut result),
        );
        (ok.0 != 0).then_some(result)
    }
}

fn send_msg(hwnd: HWND, msg: u32, w: usize, l: isize) -> bool {
    message_result(hwnd, msg, w, l).is_some()
}

fn pack_xy(x: i32, y: i32) -> isize {
    (((y as i16 as u16 as u32) << 16) | (x as i16 as u16 as u32)) as isize
}

/// Capture any visible OR occluded background window offscreen via `PrintWindow(PW_RENDERFULLCONTENT)`
/// without activating, raising, or disturbing the user's foreground window.
pub fn capture_window(hwnd: HWND) -> Option<Frame> {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w < 16 || h < 16 || w > 8192 || h > 8192 {
            return None;
        }
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            return None;
        }
        let head = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(
            Some(mem_dc),
            &BITMAPINFO { bmiHeader: head, ..Default::default() },
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        ) else {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return None;
        };
        let old = SelectObject(mem_dc, bmp.into());
        let ok = PrintWindow(hwnd.0 as isize, mem_dc.0 as isize, PW_RENDERFULLCONTENT) != 0
            || PrintWindow(hwnd.0 as isize, mem_dc.0 as isize, 0) != 0;
        let out = if ok && !bits.is_null() {
            let bgra = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
            Some(Frame { x: r.left, y: r.top, display: 0, ..Frame::new(w as u32, h as u32, bgra) })
        } else {
            None
        };
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        out
    }
}

// Packed EM_GETSEL is unambiguous up to 65534 UTF-16 code units. Never use
// a truncated prefix to prove a write to a longer document.
const MAX_EDIT_UNITS: usize = u16::MAX as usize - 1;
const UNREADABLE: &str = "待核实：无法完整读取目标编辑框";
const UNVERIFIED: &str = "待核实：后台写入结果与预期不符，请勿自动重试";

struct Editor {
    root: HWND,
    hwnd: HWND,
    pid: u32,
    thread: u32,
    class: String,
}

impl Editor {
    fn bind(root: HWND, hwnd: HWND) -> Option<Self> {
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let class = win_class(hwnd);
        (thread != 0 && is_edit_class(&class) && usable_target(root, hwnd)).then_some(Self {
            root,
            hwnd,
            pid,
            thread,
            class,
        })
    }

    fn check(&self, write: bool) -> Result<i32, &'static str> {
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(self.hwnd, Some(&mut pid)) };
        if thread != self.thread
            || pid != self.pid
            || win_class(self.hwnd) != self.class
            || !usable_target(self.root, self.hwnd)
            || !unsafe { IsWindowUnicode(self.hwnd).as_bool() }
        {
            return Err("待核实：目标编辑控件已变化或不可用");
        }
        let style = unsafe { GetWindowLongW(self.hwnd, GWL_STYLE) };
        if style & ES_PASSWORD != 0 || message_result(self.hwnd, EM_GETPASSWORDCHAR, 0, 0).ok_or(UNREADABLE)? != 0 {
            return Err("禁止读写密码框");
        }
        if write && style & ES_READONLY != 0 {
            return Err("目标编辑框只读");
        }
        Ok(style)
    }

    fn read(&self) -> Option<String> {
        self.check(false).ok()?;
        let len = message_result(self.hwnd, WM_GETTEXTLENGTH, 0, 0)?;
        if len > MAX_EDIT_UNITS {
            return None;
        }
        // One extra code unit reveals a growing document; a non-zero sentinel
        // distinguishes a genuine empty string from a handler ignoring WM_GETTEXT.
        let mut buf = vec![u16::MAX; len + 2];
        let copied = message_result(self.hwnd, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize)?;
        if copied != len
            || buf[len] != 0
            || buf[..len].contains(&0)
            || message_result(self.hwnd, WM_GETTEXTLENGTH, 0, 0)? != len
        {
            return None;
        }
        self.check(false).ok()?;
        String::from_utf16(&buf[..len]).ok()
    }
}

/// Read the unique editor only; never substitute another control or a partial result.
pub fn bg_read_text(root: HWND) -> Option<String> {
    Editor::bind(root, find_edit_child(root)?)?.read()
}

/// Compare inside the worker only. Do not log the editor's contents.
#[derive(Clone, PartialEq, Eq)]
pub struct EditSnapshot {
    hwnd: usize,
    text: String,
    selection: u32,
}

impl EditSnapshot {
    pub fn text(&self) -> &str { &self.text }
}

pub fn edit_snapshot(root: HWND, local: Option<(i32, i32)>) -> Result<EditSnapshot, &'static str> {
    let (target, _, _) = find_target_child(root, local, true).ok_or(UNREADABLE)?;
    let editor = Editor::bind(root, target).ok_or(UNREADABLE)?;
    editor.check(true)?;
    let selection = message_result(target, EM_GETSEL, 0, 0).ok_or(UNREADABLE)? as u32;
    let text = editor.read().ok_or(UNREADABLE)?;
    if selection == u32::MAX || message_result(target, EM_GETSEL, 0, 0).map(|s| s as u32) != Some(selection) {
        return Err("待核实：无法确认编辑框选区");
    }
    editor.check(true)?;
    Ok(EditSnapshot { hwnd: target.0 as usize, text, selection })
}

pub enum Click {
    Left,
    Double,
    Right,
}

pub fn bg_click(root: HWND, local_xy: Option<(i32, i32)>, click: Click) -> Result<(), &'static str> {
    let lock = window_lock(root.0 as usize);
    let _g = lock.lock().unwrap();
    let (target, (cx, cy), _) = find_target_child(root, local_xy, false).ok_or("找不到目标窗口")?;
    let lp = pack_xy(cx, cy);
    // A message handler can destroy, disable or reparent its control. Check
    // membership before every subsequent message, including a button release.
    let dispatch = |msg, mask| usable_target(root, target) && send_msg(target, msg, mask, lp);
    let pair = |down, up, mask| {
        let pressed = dispatch(down, mask);
        let released = dispatch(up, 0);
        pressed && released
    };
    let ok = dispatch(WM_MOUSEMOVE, 0)
        && match click {
            Click::Left => pair(WM_LBUTTONDOWN, WM_LBUTTONUP, 1),
            Click::Right => pair(WM_RBUTTONDOWN, WM_RBUTTONUP, 2),
            Click::Double => pair(WM_LBUTTONDOWN, WM_LBUTTONUP, 1) && pair(WM_LBUTTONDBLCLK, WM_LBUTTONUP, 1),
        };
    ok.then_some(()).ok_or("待核实：点击目标已改变或未响应")
}

pub fn bg_scroll(
    root: HWND,
    local_xy: Option<(i32, i32)>,
    down: bool,
    notches: i32,
) -> Result<(i32, i32), &'static str> {
    let lock = window_lock(root.0 as usize);
    let _g = lock.lock().unwrap();
    let (target, _, screen_xy) = find_target_child(root, local_xy, false).ok_or("找不到目标窗口")?;
    if i16::try_from(screen_xy.0).is_err() || i16::try_from(screen_xy.1).is_err() {
        return Err("滚动坐标越界");
    }
    let delta: i16 = if down { -120 } else { 120 };
    let wp = ((delta as u16) as usize) << 16;
    let lp = pack_xy(screen_xy.0, screen_xy.1);
    for _ in 0..notches.clamp(1, 30) {
        if !usable_target(root, target) || !send_msg(target, WM_MOUSEWHEEL, wp, lp) {
            return Err("待核实：滚动目标已改变或未响应");
        }
    }
    Ok(screen_xy)
}

fn normalized_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// One undoable edit at the caret/selection; no synthetic click, focus change,
/// clipboard, fallback to foreground, or second attempt if verification fails.
pub fn bg_type_text(root: HWND, local_xy: Option<(i32, i32)>, text: &str) -> Result<(i32, i32), &'static str> {
    bg_type_text_checked(root, local_xy, text, None)
}

pub fn bg_type_text_checked(root: HWND, local_xy: Option<(i32, i32)>, text: &str, inspected: Option<&EditSnapshot>) -> Result<(i32, i32), &'static str> {
    let lock = window_lock(root.0 as usize);
    let _g = lock.lock().unwrap();
    if text.is_empty() || text.contains('\0') || text.encode_utf16().count() > MAX_EDIT_UNITS {
        return Err("输入文本为空、含空字符或超出可核实长度");
    }
    let (target, (cx, cy), screen_xy) =
        find_target_child(root, local_xy, true).ok_or("待核实：没有唯一可用的编辑框或坐标越界，未发送文字")?;
    let editor = Editor::bind(root, target).ok_or(UNREADABLE)?;
    let style = editor.check(true)?;
    let input = normalized_lines(text);
    if style & ES_MULTILINE == 0 && input.contains('\n') {
        return Err("单行编辑框不接受换行");
    }
    let before = editor.read().ok_or(UNREADABLE)?;
    let rich = !editor.class.eq_ignore_ascii_case("edit");
    // RichEdit counts one CR per line ending; plain Edit counts both CR and LF.
    let prior = if rich { normalized_lines(&before) } else { before.clone() };
    let payload = input.replace('\n', if rich { "\r" } else { "\r\n" });
    let mut expected: Vec<u16> = prior.encode_utf16().collect();
    let mut wide: Vec<u16> = payload.encode_utf16().collect();

    let selection = message_result(target, EM_GETSEL, 0, 0).ok_or(UNREADABLE)? as u32;
    if inspected.is_some_and(|s| s.hwnd != target.0 as usize || s.text != before || s.selection != selection) {
        return Err("待核实：生成期间编辑框、正文或选区已变化，未写入");
    }
    let (start, end) = if local_xy.is_some() && !before.is_empty() {
        // RichEdit's EM_CHARFROMPOS takes a POINTL pointer instead of a packed
        // coordinate. Do not guess a caret or pass a foreign-process pointer.
        if rich {
            return Err("待核实：无法安全定位富文本插入点，未发送文字");
        }
        let pos = message_result(target, EM_CHARFROMPOS, 0, pack_xy(cx, cy)).ok_or(UNREADABLE)? & 0xffff;
        (pos, pos)
    } else {
        ((selection & 0xffff) as usize, (selection >> 16) as usize)
    };
    if start > end || end > expected.len() {
        return Err(UNREADABLE);
    }
    expected.splice(start..end, wide.iter().copied());
    let expected = normalized_lines(&String::from_utf16(&expected).map_err(|_| UNREADABLE)?);
    if expected == normalized_lines(&before) {
        return Err("待核实：替换前后内容相同，未发送文字");
    }
    let limit = message_result(target, EM_GETLIMITTEXT, 0, 0).ok_or(UNREADABLE)?;
    let units = expected.encode_utf16().count();
    let with_crlf = units + expected.matches('\n').count();
    if with_crlf > MAX_EDIT_UNITS || (if rich { units } else { with_crlf }) > limit {
        return Err("输入超出目标编辑框或完整回读长度限制");
    }
    editor.check(true)?;
    if local_xy.is_some() && !send_msg(target, EM_SETSEL, start, end as isize) {
        return Err("待核实：无法定位插入点，未发送文字");
    }
    if message_result(target, EM_GETSEL, 0, 0).map(|v| v as u32) != Some((start | (end << 16)) as u32)
        || editor.read().as_deref() != Some(&before)
    {
        return Err("待核实：写入前选区或内容变化，未发送文字");
    }
    wide.push(0);
    editor.check(true)?;
    if !send_msg(target, EM_REPLACESEL, 1, wide.as_ptr() as isize) {
        return Err(UNVERIFIED);
    }
    let after = editor.read().ok_or(UNVERIFIED)?;
    if normalized_lines(&after) != expected {
        return Err(UNVERIFIED);
    }
    Ok(screen_xy)
}

pub fn bg_key(root: HWND, local_xy: Option<(i32, i32)>, keys: &str) -> Result<(i32, i32), &'static str> {
    let lock = window_lock(root.0 as usize);
    let _g = lock.lock().unwrap();
    let (target, _, screen_xy) = find_target_child(root, local_xy, true).ok_or("找不到目标窗口")?;
    let editor = Editor::bind(root, target).ok_or(UNREADABLE)?;
    editor.check(true)?;
    let combo = Combo::parse(keys).map_err(|_| "未知按键名")?;
    let mut pressed = 0;
    let mut ok = true;
    for &vk in &combo.keys {
        editor.check(true)?;
        pressed += 1;
        if !send_msg(target, WM_KEYDOWN, vk as usize, 1) {
            ok = false;
            break;
        }
    }
    for &vk in combo.keys[..pressed].iter().rev() {
        editor.check(false)?;
        ok &= send_msg(target, WM_KEYUP, vk as usize, 1);
    }
    ok.then_some(screen_xy).ok_or("后台按键未响应")
}

pub fn bg_window_ctrl(root: HWND, op: &str) -> Result<(), &'static str> {
    let lock = window_lock(root.0 as usize);
    let _g = lock.lock().unwrap();
    if !is_root(root) {
        return Err("无效的顶层窗口");
    }
    let pid = window_pid(root).ok_or("窗口已关闭")?;
    let class = win_class(root);
    let op = op.trim().to_ascii_lowercase();
    unsafe {
        let sent = match op.as_str() {
            "minimize" => ShowWindowAsync(root, SW_SHOWMINNOACTIVE).as_bool(),
            "restore" => ShowWindowAsync(root, SW_SHOWNOACTIVATE).as_bool(),
            "close" => PostMessageW(Some(root), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok(),
            "to_background" => SetWindowPos(
                root,
                Some(HWND_BOTTOM),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            )
            .is_ok(),
            "to_front" | "maximize" => return Err("后台操作禁止激活窗口"),
            _ => return Err("未知窗口控制指令"),
        };
        if !sent {
            return Err("后台窗口控制请求未送达");
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            if !IsWindow(Some(root)).as_bool() {
                return (op == "close").then_some(()).ok_or("窗口已关闭");
            }
            if window_pid(root) != Some(pid) || win_class(root) != class || !is_root(root) {
                return Err("待核实：窗口身份已变更");
            }
            let confirmed = match op.as_str() {
                "minimize" => IsIconic(root).as_bool(),
                "restore" => IsWindowVisible(root).as_bool() && !IsIconic(root).as_bool() && !IsZoomed(root).as_bool(),
                "to_background" => GetWindow(root, GW_HWNDLAST).ok() == Some(root) && GetForegroundWindow() != root,
                _ => false,
            };
            if confirmed {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("待核实：未观察到预期窗口状态");
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Controls::EM_LIMITTEXT;
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};

    // The popup is never shown. Dropping it also destroys all of its controls.
    struct Host(HWND);

    impl Host {
        fn new() -> Self {
            Self(unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("fixture"),
                    WS_POPUP,
                    -4000,
                    0,
                    320,
                    160,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            })
        }

        fn child(&self, class: PCWSTR, text: PCWSTR, x: i32, style: i32) -> HWND {
            unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    text,
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style as u32),
                    x,
                    10,
                    140,
                    130,
                    Some(self.0),
                    None,
                    None,
                    None,
                )
                .unwrap()
            }
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    fn info(n: usize, process: &str, title: &str) -> WinInfo {
        WinInfo {
            id: format!("W{n}"),
            hwnd: 40 + n,
            pid: 100 + n as u32,
            process: process.into(),
            title: title.into(),
            class: "Example".into(),
            rect: [0, 0, 300, 200],
            foreground: false,
            minimized: false,
            has_edit: false,
        }
    }

    #[test]
    fn snapshot_matches_unique_ids_handles_aliases_and_substrings_only() {
        let a = info(1, "Notepad.exe", "甲 草稿 W99 0xFFFF");
        let b = info(2, "notepad.exe", "乙 草稿");
        let c = info(3, "chrome.exe", "记事本");
        let snapshot = [a.clone(), b.clone(), c.clone()];
        assert_eq!(select_target(" w2 ", &snapshot), Ok(b.clone()));
        assert_eq!(select_target("0X2A", &snapshot), Ok(b));
        assert_eq!(select_target("谷歌浏览器", &snapshot), Ok(c));
        assert_eq!(select_target("甲", &snapshot), Ok(a));
        for invalid in ["", "W99", "0xFFFF", "记事本", "NotePad", "草稿", "new:记事本", "不存在"] {
            assert!(select_target(invalid, &snapshot).is_err(), "{invalid}");
        }
        assert!(select_target("记事本", &[]).is_err());
        assert!(select_target("记事本", &snapshot[2..]).is_err());
    }

    #[test]
    fn direct_builtin_selectors_never_bind_to_another_apps_title() {
        let unrelated = info(1, "other.exe", "系统信息 msinfo32 System Information mspaint taskmgr");
        for (name, exe) in [
            ("系统信息", "MSINFO32.EXE"),
            ("msinfo32", "msinfo32.exe"),
            ("System Information", "msinfo32.exe"),
            ("mspaint", "mspaint.exe"),
            ("taskmgr", "Taskmgr.exe"),
        ] {
            let exact = info(2, exe, "fixture");
            assert!(select_target(name, std::slice::from_ref(&unrelated)).is_err(), "{name}");
            assert_eq!(select_target(name, &[unrelated.clone(), exact.clone()]), Ok(exact), "{name}");
            assert!(select_target(name, &[info(3, exe, "A"), info(4, exe, "B")]).is_err(), "{name}");
        }
    }

    #[test]
    fn live_identity_requires_a_matching_top_level_window_not_visibility() {
        let host = Host::new();
        let child = host.child(w!("EDIT"), w!(""), 10, 0);
        let hwnd = host.0.0 as usize;
        let pid = std::process::id();
        let class = win_class(host.0);
        assert!(matches_target(hwnd, pid, &class));
        assert!(!matches_target(hwnd, pid + 1, &class));
        assert!(!matches_target(hwnd, pid, "other"));
        assert!(!matches_target(child.0 as usize, pid, &win_class(child)));
        assert!(!matches_target(0, pid, &class));
        drop(host);
        assert!(!matches_target(hwnd, pid, &class));
    }

    #[test]
    fn runtime_fix_open_only_handoff_requires_one_new_visible_app() {
        let old = info(1, "CalculatorApp.exe", "Old");
        let mut fresh = info(2, "CalculatorApp.exe", "New");
        fresh.minimized = false;
        let before = HashSet::from([old.hwnd]);
        let mut windows = vec![old, info(3,"other.exe","CalculatorApp.exe")];
        assert!(observed_launch(&windows, &before, "calc.exe").is_none());
        windows.push(fresh.clone());
        assert_eq!(observed_launch(&windows, &before, "calc.exe"), Some(fresh.clone()));
        assert!(observed_launch(&windows, &before, "notepad.exe").is_none());
        windows.push(WinInfo { hwnd: 42, ..fresh });
        assert!(observed_launch(&windows, &before, "calc.exe").is_none());
    }

    #[test]
    fn new_window_requires_unique_new_handle_from_launched_process() {
        let old = info(1, "notepad.exe", "Old");
        let other = info(2, "notepad.exe", "Unrelated");
        let mut fresh = info(3, "NOTEPAD.EXE", "Fresh");
        fresh.pid = old.pid;
        let mut wrong = info(4, "other.exe", "Also unrelated");
        wrong.pid = old.pid;
        let before = HashSet::from([old.hwnd]);
        let pid = old.pid;
        let mut after = vec![old, other, wrong];
        assert!(new_window(&after, &before, pid, "notepad.exe").is_none());
        after.push(fresh.clone());
        assert_eq!(new_window(&after, &before, pid, "notepad.exe"), Some(fresh.clone()));
        after.push(WinInfo { hwnd: 49, ..fresh });
        assert!(new_window(&after, &before, pid, "notepad.exe").is_none());
    }

    #[test]
    fn foreground_operations_are_rejected_without_showing_the_hidden_window() {
        let host = Host::new();
        for op in ["to_front", "maximize"] {
            assert!(bg_window_ctrl(host.0, op).is_err());
            assert!(!unsafe { IsWindowVisible(host.0).as_bool() });
        }
    }

    #[test]
    fn out_of_bounds_or_non_edit_point_never_falls_back_to_an_editor() {
        let host = Host::new();
        host.child(w!("EDIT"), w!(""), 10, ES_MULTILINE);
        host.child(w!("STATIC"), w!("label"), 170, 0);
        for p in [(-1, 15), (15, -1), (320, 15), (15, 160), (i32::MAX, 1)] {
            assert!(find_target_child(host.0, Some(p), false).is_none(), "{p:?}");
            assert!(find_target_child(host.0, Some(p), true).is_none(), "{p:?}");
        }
        assert!(bg_click(host.0, Some((-1, 15)), Click::Left).is_err());
        assert!(bg_scroll(host.0, Some((15, 160)), true, 1).is_err());
        for p in [(160, 25), (175, 25)] {
            assert!(bg_type_text(host.0, Some(p), "no").is_err());
            assert!(bg_key(host.0, Some(p), "enter").is_err());
        }
        assert_eq!(bg_read_text(host.0).as_deref(), Some(""));
    }

    #[test]
    fn unaddressed_ambiguous_edit_is_rejected_and_explicit_point_targets_only_one() {
        let host = Host::new();
        let left = host.child(w!("EDIT"), w!("other"), 10, ES_MULTILINE);
        let right = host.child(w!("EDIT"), w!(""), 170, ES_MULTILINE);
        assert!(bg_type_text(host.0, None, "wrong").is_err());
        assert!(bg_read_text(host.0).is_none());
        bg_type_text(host.0, Some((180, 15)), "right").unwrap();
        assert_eq!(win_text(left), "other");
        assert_eq!(win_text(right), "right");
        assert_ne!(unsafe { GetForegroundWindow() }, host.0);
    }

    #[test]
    fn read_only_disabled_or_masked_edit_is_not_modified() {
        for style in [ES_READONLY, ES_PASSWORD, WS_DISABLED.0 as i32] {
            let host = Host::new();
            let edit = host.child(w!("EDIT"), w!("original"), 10, style);
            assert!(bg_type_text(host.0, None, "replacement").is_err(), "style={style}");
            assert_eq!(win_text(edit), "original");
            if style == ES_PASSWORD {
                assert!(bg_read_text(host.0).is_none());
            }
        }
    }

    #[test]
    fn ignored_write_is_not_confirmed_by_text_already_present() {
        unsafe extern "system" fn ignore_write(h: HWND, m: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
            match m {
                WM_CHAR | WM_SETTEXT | windows::Win32::UI::Controls::EM_REPLACESEL => LRESULT(0),
                _ => unsafe { DefSubclassProc(h, m, w, l) },
            }
        }
        let host = Host::new();
        let edit = host.child(w!("EDIT"), w!("existing"), 10, ES_MULTILINE);
        assert!(unsafe { SetWindowSubclass(edit, Some(ignore_write), 1, 0).as_bool() });
        assert!(bg_type_text(host.0, None, "existing").is_err());
        assert_eq!(win_text(edit), "existing");
    }

    #[test]
    fn a_control_accepting_only_a_prefix_is_not_retried_or_reported_as_success() {
        unsafe extern "system" fn truncate(h: HWND, m: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
            let lp = if m == EM_REPLACESEL { LPARAM(w!("a").as_ptr() as isize) } else { l };
            unsafe { DefSubclassProc(h, m, w, lp) }
        }
        let host = Host::new();
        let edit = host.child(w!("EDIT"), w!(""), 10, ES_MULTILINE);
        assert!(unsafe { SetWindowSubclass(edit, Some(truncate), 3, 0).as_bool() });
        assert!(bg_type_text(host.0, None, "abc").unwrap_err().starts_with("待核实"));
        assert_eq!(win_text(edit), "a");
    }

    #[test]
    fn a_reparented_child_never_receives_the_rest_of_an_input_sequence() {
        unsafe extern "system" fn move_child(
            h: HWND,
            m: u32,
            w: WPARAM,
            l: LPARAM,
            _: usize,
            parent: usize,
        ) -> LRESULT {
            match m {
                WM_MOUSEMOVE | WM_MOUSEWHEEL => unsafe {
                    if SetParent(h, Some(HWND(parent as _))).ok() == Some(HWND(parent as _)) {
                        let _ = SetWindowTextW(h, w!("extra wheel"));
                    }
                    LRESULT(0)
                },
                WM_LBUTTONDOWN | WM_LBUTTONUP => unsafe {
                    let _ = SetWindowTextW(h, w!("extra click"));
                    LRESULT(0)
                },
                _ => unsafe { DefSubclassProc(h, m, w, l) },
            }
        }
        let (first, other) = (Host::new(), Host::new());
        for scroll in [true, false] {
            let target = first.child(w!("STATIC"), w!("untouched"), 10, 0);
            assert!(unsafe { SetWindowSubclass(target, Some(move_child), 4, other.0.0 as usize).as_bool() });
            let result = if scroll {
                bg_scroll(first.0, Some((20, 20)), true, 2).map(drop)
            } else {
                bg_click(first.0, Some((20, 20)), Click::Left)
            };
            assert_eq!(unsafe { GetParent(target) }.ok(), Some(other.0));
            assert_eq!(win_text(target), "untouched");
            assert!(result.is_err());
        }
    }

    #[test]
    fn mismatched_readback_is_pending_and_stops_before_writing() {
        unsafe extern "system" fn short_read(h: HWND, m: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
            match m {
                WM_GETTEXTLENGTH => LRESULT(9),
                _ => unsafe { DefSubclassProc(h, m, w, l) },
            }
        }
        let host = Host::new();
        let edit = host.child(w!("EDIT"), w!("existing"), 10, ES_MULTILINE);
        assert!(unsafe { SetWindowSubclass(edit, Some(short_read), 2, 0).as_bool() });
        assert!(bg_read_text(host.0).is_none());
        assert!(bg_type_text(host.0, None, "ok").unwrap_err().starts_with("待核实"));
        assert_eq!(win_text(edit), "existing");
    }

    #[test]
    fn unsupported_controls_are_never_typed_into() {
        let host = Host::new();
        host.child(w!("STATIC"), w!("not an edit"), 10, 0);
        assert!(bg_type_text(host.0, None, "no").unwrap_err().starts_with("待核实"));
        assert!(bg_key(host.0, None, "enter").is_err());
    }

    #[test]
    fn text_limit_or_invalid_payload_cannot_report_a_full_write() {
        let host = Host::new();
        let edit = host.child(w!("EDIT"), w!(""), 10, ES_MULTILINE);
        assert!(send_msg(edit, EM_LIMITTEXT, 3, 0));
        for text in ["", "a\0b", "abcd"] {
            assert!(bg_type_text(host.0, None, text).is_err(), "{text:?}");
        }
        assert_eq!(win_text(edit), "");
    }

    #[test]
    fn edit_snapshot_detects_changes_in_editor_content_and_selection() {
        let host = Host::new();
        let edit = host.child(w!("EDIT"), w!("abc"), 10, ES_MULTILINE);
        let initial = edit_snapshot(host.0, None).unwrap();
        assert!(initial == edit_snapshot(host.0, Some((20, 20))).unwrap());
        assert!(send_msg(edit, EM_SETSEL, 1, 2));
        assert!(initial != edit_snapshot(host.0, None).unwrap());
        unsafe { SetWindowTextW(edit, w!("xyz")).unwrap() };
        assert!(send_msg(edit, EM_SETSEL, 0, 0));
        assert!(initial != edit_snapshot(host.0, None).unwrap());
        unsafe { DestroyWindow(edit).unwrap() };
        host.child(w!("EDIT"), w!("abc"), 10, ES_MULTILINE);
        assert!(initial != edit_snapshot(host.0, None).unwrap());
    }

    #[test]
    fn verified_selection_replacement_preserves_utf16_suffix_and_line_breaks() {
        let host = Host::new();
        let edit = host.child(w!("EDIT"), w!("🐟abc尾"), 10, ES_MULTILINE);
        assert!(send_msg(edit, EM_SETSEL, 2, 5));
        bg_type_text(host.0, None, "开\n\t📖\r\n末").unwrap();
        assert_eq!(bg_read_text(host.0).as_deref(), Some("🐟开\r\n\t📖\r\n末尾"));
    }

    #[test]
    fn rich_edit_tracks_the_caret_after_multiline_text_without_guessing_a_point() {
        use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
        use windows::Win32::UI::Controls::RichEdit::MSFTEDIT_CLASS;
        let library = unsafe { LoadLibraryExW(w!("Msftedit.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.unwrap();
        let host = Host::new();
        host.child(MSFTEDIT_CLASS, w!(""), 10, ES_MULTILINE);
        bg_type_text(host.0, None, "甲\r\n乙🐟").unwrap();
        bg_type_text(host.0, None, "末").unwrap();
        assert!(bg_type_text(host.0, Some((20, 20)), "no").is_err());
        assert_eq!(normalized_lines(&bg_read_text(host.0).unwrap()), "甲\n乙🐟末");
        drop(host);
        unsafe { windows::Win32::Foundation::FreeLibrary(library).unwrap() };
    }

    #[test]
    fn ignored_close_request_does_not_count_as_closed() {
        let host = Host::new();
        // A posted WM_CLOSE isn't processed until the owner pumps messages.
        assert!(bg_window_ctrl(host.0, "close").is_err());
        assert!(unsafe { IsWindow(Some(host.0)).as_bool() });
    }

    #[test]
    fn background_edit_controls_receive_parallel_text_and_read_back_without_focus() {
        extern "system" fn host_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        let module = unsafe { GetModuleHandleW(None).unwrap() };
        let class = w!("fish-skydive-bg-win-test");
        unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(host_proc),
                hInstance: module.into(),
                lpszClassName: class,
                ..Default::default()
            });
        }

        let spawn_editor = |x: i32| {
            let (tx, rx) = channel();
            let handle = std::thread::spawn(move || unsafe {
                let module = GetModuleHandleW(None).unwrap();
                let root = CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("fish-skydive-bg-win-test"),
                    w!("bg-host"),
                    WS_POPUP,
                    x,
                    0,
                    240,
                    160,
                    None,
                    None,
                    Some(module.into()),
                    None,
                )
                .unwrap();
                let _edit = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("EDIT"),
                    w!(""),
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x0004), // ES_MULTILINE
                    10,
                    10,
                    220,
                    140,
                    Some(root),
                    None,
                    Some(module.into()),
                    None,
                )
                .unwrap();
                tx.send(root.0 as usize).unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() && msg.message != WM_APP {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = DestroyWindow(root);
            });
            (HWND(rx.recv_timeout(Duration::from_secs(3)).unwrap() as _), handle)
        };

        let (w1, h1) = spawn_editor(-4000);
        let (w2, h2) = spawn_editor(-3700);
        let (w1_raw, w2_raw) = (w1.0 as usize, w2.0 as usize);
        // Write to BOTH windows concurrently on 2 threads without ever activating them or moving the mouse!
        let (r1, r2) = std::thread::scope(|s| {
            let a = s.spawn(move || bg_type_text(HWND(w1_raw as _), None, "Hello 左窗"));
            let b = s.spawn(move || bg_type_text(HWND(w2_raw as _), None, "World 右窗"));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert!(r1.is_ok(), "{r1:?}");
        assert!(r2.is_ok(), "{r2:?}");
        assert_eq!(bg_read_text(w1).as_deref(), Some("Hello 左窗"));
        assert_eq!(bg_read_text(w2).as_deref(), Some("World 右窗"));

        unsafe {
            let _ = PostMessageW(Some(w1), WM_APP, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(w2), WM_APP, WPARAM(0), LPARAM(0));
        }
        h1.join().unwrap();
        h2.join().unwrap();
    }
}
