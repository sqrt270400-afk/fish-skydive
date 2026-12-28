//! Operate visible client areas across multiple windows concurrently without moving the shared desktop cursor.
//! Each root window owns an ordered lane; independent windows and parallel app launches execute simultaneously.
use crate::keys::{Combo, ENTER, TAB};
use crate::pointer_lease::Point;
use std::collections::BTreeMap;
use std::thread;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Debug, PartialEq)]
pub enum WindowOp {
    Click { x: i32, y: i32 },
    DoubleClick { x: i32, y: i32 },
    RightClick { x: i32, y: i32 },
    Scroll { x: i32, y: i32, down: bool, notches: i32 },
    TypeText { x: i32, y: i32, text: String },
    Key { x: i32, y: i32, keys: String },
    OpenApp { name: String },
}

impl WindowOp {
    pub fn point(&self) -> Option<Point> {
        match *self {
            Self::Click { x, y }
            | Self::DoubleClick { x, y }
            | Self::RightClick { x, y }
            | Self::Scroll { x, y, .. }
            | Self::TypeText { x, y, .. }
            | Self::Key { x, y, .. } => Some((x, y)),
            Self::OpenApp { .. } => None,
        }
    }

    pub fn with_point(mut self, put: impl Fn(Point) -> Point) -> Self {
        match &mut self {
            Self::Click { x, y }
            | Self::DoubleClick { x, y }
            | Self::RightClick { x, y }
            | Self::Scroll { x, y, .. }
            | Self::TypeText { x, y, .. }
            | Self::Key { x, y, .. } => {
                (*x, *y) = put((*x, *y));
            }
            Self::OpenApp { .. } => {}
        }
        self
    }

    pub fn is_private(&self) -> bool {
        matches!(self, Self::TypeText { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Target {
    root: usize,
    hwnd: usize,
    thread: u32,
    pid: u32,
    screen: Point,
    local: Point,
}

fn resolve(screen: Point) -> Option<Target> {
    unsafe {
        let mut pt = POINT { x: screen.0, y: screen.1 };
        let hwnd = WindowFromPoint(pt);
        let root = GetAncestor(hwnd, GA_ROOT);
        let mut pid = 0;
        let thread = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if thread == 0
            || root.0.is_null()
            || pid == std::process::id()
            || !IsWindowVisible(hwnd).as_bool()
            || !IsWindowEnabled(hwnd).as_bool()
            || !IsWindowEnabled(root).as_bool()
            || !ScreenToClient(hwnd, &mut pt).as_bool()
        {
            return None;
        }
        let mut rect = RECT::default();
        GetClientRect(hwnd, &mut rect).ok()?;
        if pt.x < 0
            || pt.y < 0
            || pt.x >= rect.right
            || pt.y >= rect.bottom
            || pt.x > i16::MAX as i32
            || pt.y > i16::MAX as i32
        {
            return None;
        }
        Some(Target { root: root.0 as usize, hwnd: hwnd.0 as usize, thread, pid, screen, local: (pt.x, pt.y) })
    }
}

fn send_msg(hwnd: HWND, message: u32, wparam: usize, lparam: isize) -> bool {
    unsafe {
        SendMessageTimeoutW(
            hwnd,
            message,
            WPARAM(wparam),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
            120,
            None,
        )
        .0 != 0
    }
}

fn same_owner(hwnd: HWND, t: &Target) -> bool {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) == t.thread && pid == t.pid }
}

fn pack_xy(x: i32, y: i32) -> isize {
    (((y as i16 as u16 as u32) << 16) | (x as i16 as u16 as u32)) as isize
}

fn deliver(t: &Target) -> bool {
    let hwnd = HWND(t.hwnd as _);
    let xy = pack_xy(t.local.0, t.local.1);
    let down = send_msg(hwnd, WM_LBUTTONDOWN, 1, xy);
    // Always pair a possibly delivered down, including on cancellation/timeout.
    if !same_owner(hwnd, t) {
        return false;
    }
    send_msg(hwnd, WM_LBUTTONUP, 0, xy) && down
}

fn deliver_op(t: &Target, op: &WindowOp) -> bool {
    let hwnd = HWND(t.hwnd as _);
    let xy = pack_xy(t.local.0, t.local.1);
    match op {
        WindowOp::Click { .. } => deliver(t),
        WindowOp::DoubleClick { .. } => {
            if !deliver(t) || !same_owner(hwnd, t) {
                return false;
            }
            let dbl = send_msg(hwnd, WM_LBUTTONDBLCLK, 1, xy);
            if !same_owner(hwnd, t) {
                return false;
            }
            send_msg(hwnd, WM_LBUTTONUP, 0, xy) && dbl
        }
        WindowOp::RightClick { .. } => {
            let down = send_msg(hwnd, WM_RBUTTONDOWN, 2, xy);
            if !same_owner(hwnd, t) {
                return false;
            }
            send_msg(hwnd, WM_RBUTTONUP, 0, xy) && down
        }
        WindowOp::Scroll { down, notches, .. } => {
            let delta: i16 = if *down { -120 } else { 120 };
            let wp = ((delta as u16) as usize) << 16;
            let lp = pack_xy(t.screen.0, t.screen.1);
            for _ in 0..(*notches).clamp(1, 30) {
                if !same_owner(hwnd, t) || !send_msg(hwnd, WM_MOUSEWHEEL, wp, lp) {
                    return false;
                }
            }
            true
        }
        WindowOp::TypeText { text, .. } => {
            // Focus/position caret in target control, then stream UTF-16 WM_CHAR directly to the window.
            let _ = deliver(t);
            let normalized = text.replace("\r\n", "\n");
            for ch in normalized.chars() {
                if !same_owner(hwnd, t) {
                    return false;
                }
                let ok = match ch {
                    '\n' | '\r' => {
                        send_msg(hwnd, WM_KEYDOWN, ENTER as usize, 1)
                            && send_msg(hwnd, WM_KEYUP, ENTER as usize, 1)
                    }
                    '\t' => {
                        send_msg(hwnd, WM_KEYDOWN, TAB as usize, 1)
                            && send_msg(hwnd, WM_KEYUP, TAB as usize, 1)
                    }
                    c => {
                        let mut buf = [0u16; 2];
                        c.encode_utf16(&mut buf).iter().all(|&u| send_msg(hwnd, WM_CHAR, u as usize, 1))
                    }
                };
                if !ok {
                    return false;
                }
            }
            true
        }
        WindowOp::Key { keys, .. } => {
            let Ok(combo) = Combo::parse(keys) else { return false };
            for &vk in &combo.keys {
                if !same_owner(hwnd, t) || !send_msg(hwnd, WM_KEYDOWN, vk as usize, 1) {
                    return false;
                }
            }
            for &vk in combo.keys.iter().rev() {
                if !same_owner(hwnd, t) {
                    return false;
                }
                let _ = send_msg(hwnd, WM_KEYUP, vk as usize, 1);
            }
            true
        }
        WindowOp::OpenApp { name } => crate::fast_launch::launch_app(name),
    }
}

fn lanes(targets: &[Target], click: impl Fn(&Target) -> bool + Sync) -> Vec<usize> {
    let mut groups = BTreeMap::new();
    for (i, target) in targets.iter().enumerate() {
        groups.entry(target.root).or_insert_with(Vec::new).push((i + 1, target));
    }
    let mut sent = thread::scope(|scope| {
        let mut handles = Vec::new();
        for group in groups.into_values() {
            let click = &click;
            handles.push(scope.spawn(move || {
                let mut done = Vec::new();
                for (index, target) in group {
                    if !click(target) {
                        break;
                    }
                    done.push(index);
                }
                done
            }));
        }
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect::<Vec<_>>()
    });
    sent.sort_unstable();
    sent
}

/// None means no messages went out. A partial result must never be replayed automatically.
pub fn batch(points: &[Point], valid: impl Fn(Point) -> bool + Sync) -> Option<Vec<usize>> {
    if !(1..=8).contains(&points.len()) {
        return None;
    }
    let targets: Vec<_> = points.iter().copied().map(resolve).collect::<Option<_>>()?;
    Some(lanes(&targets, |t| {
        valid(t.screen) && resolve(t.screen).as_ref() == Some(t) && deliver(t)
    }))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LaneKey {
    Window(usize),
    Launch(usize),
}

enum Planned<'a> {
    Window(Target, &'a WindowOp),
    Launch(&'a str),
}

fn run_planned<'a>(
    items: Vec<(LaneKey, usize, Planned<'a>)>,
    exec_window: impl Fn(&Target, &WindowOp) -> bool + Sync,
    exec_launch: impl Fn(&str) -> bool + Sync,
) -> Vec<usize> {
    let mut groups: BTreeMap<LaneKey, Vec<(usize, Planned<'a>)>> = BTreeMap::new();
    for (key, idx, planned) in items {
        groups.entry(key).or_default().push((idx, planned));
    }
    let mut sent = thread::scope(|scope| {
        let mut handles = Vec::new();
        for group in groups.into_values() {
            let exec_window = &exec_window;
            let exec_launch = &exec_launch;
            handles.push(scope.spawn(move || {
                let mut done = Vec::new();
                for (index, planned) in group {
                    let ok = match planned {
                        Planned::Window(ref t, op) => exec_window(t, op),
                        Planned::Launch(name) => exec_launch(name),
                    };
                    if !ok {
                        break;
                    }
                    done.push(index);
                }
                done
            }));
        }
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect::<Vec<_>>()
    });
    sent.sort_unstable();
    sent
}

fn snapshot_point(screen: Point, snapshot: &[crate::windows_ctl::WinInfo]) -> Result<(&crate::windows_ctl::WinInfo, Point), &'static str> {
    let w = snapshot.iter().find(|w| !w.minimized && w.rect[0] <= screen.0 && screen.0 < w.rect[2]
        && w.rect[1] <= screen.1 && screen.1 < w.rect[3]).ok_or("原截图没有目标窗口")?;
    Ok((w, (screen.0 - w.rect[0], screen.1 - w.rect[1])))
}

/// Reserve the same queue as background_windows, before the model starts generating.
pub fn bind_direct_write(screen: Point, snapshot: &[crate::windows_ctl::WinInfo]) -> Result<(crate::bg_runner::Target, Point), &'static str> {
    let target = resolve(screen).ok_or("目标坐标不是可用的可见窗口客户区")?;
    let (w, local) = snapshot_point(screen, snapshot)?;
    if (target.root, target.pid) != (w.hwnd, w.pid) { return Err("目标窗口已变化"); }
    Ok((crate::bg_runner::Target::existing(w), local))
}

/// Translate legacy desktop coordinates exactly once. Never send a mixed batch
/// to the old threaded executor if any target cannot be pinned to the snapshot.
pub fn window_tasks(ops: Vec<WindowOp>, snapshot: &[crate::windows_ctl::WinInfo]) -> Result<Vec<crate::bg_runner::BgWindowTask>, &'static str> {
    use crate::bg_runner::{BgWinOp as Op, BgWindowTask};
    let mut tasks: Vec<BgWindowTask> = Vec::new();
    for op in ops {
        let screen = op.point().ok_or("请将打开程序与坐标操作分开执行")?;
        let (w, (x, y)) = snapshot_point(screen, snapshot)?;
        let (x, y) = (Some(x), Some(y));
        let local = match op {
            WindowOp::Click { .. } => Op::Click { x, y },
            WindowOp::DoubleClick { .. } => Op::DoubleClick { x, y },
            WindowOp::RightClick { .. } => Op::RightClick { x, y },
            WindowOp::Scroll { down, notches, .. } => Op::Scroll { x, y, down, notches },
            WindowOp::TypeText { text, .. } => Op::TypeText { x, y, text },
            WindowOp::Key { keys, .. } => Op::Key { x, y, keys },
            WindowOp::OpenApp { .. } => return Err("请单独启动程序"),
        };
        local.point()?;
        if let Some(t) = tasks.iter_mut().find(|t| t.window == w.id) {
            t.ops.push(local);
        } else {
            if tasks.len() == 8 { return Err("每批最多八个窗口"); }
            tasks.push(BgWindowTask { role: String::new(), window: w.id.clone(), goal: String::new(),
                ops: vec![local], generate_and_write: false, see_window: false });
        }
    }
    Ok(tasks)
}

/// Execute 1..=16 operations concurrently across independent windows and app launches.
/// Operations targeting the same root window execute sequentially in that window's lane.
/// Returns `None` if validation fails before anything is sent.
pub fn execute_parallel(ops: &[WindowOp], valid: impl Fn(Point) -> bool + Sync) -> Option<Vec<usize>> {
    if !(1..=16).contains(&ops.len()) {
        return None;
    }
    let mut items = Vec::with_capacity(ops.len());
    for (i, op) in ops.iter().enumerate() {
        match op {
            WindowOp::OpenApp { name } => {
                if name.trim().is_empty() {
                    return None;
                }
                items.push((LaneKey::Launch(i), i + 1, Planned::Launch(name.as_str())));
            }
            _ => {
                let pt = op.point()?;
                let target = resolve(pt)?;
                items.push((LaneKey::Window(target.root), i + 1, Planned::Window(target, op)));
            }
        }
    }
    Some(run_planned(
        items,
        |t, op| valid(t.screen) && resolve(t.screen).as_ref() == Some(t) && deliver_op(t, op),
        |name| crate::fast_launch::launch_app(name),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Barrier, Mutex};

    fn target(root: usize, hwnd: usize) -> Target {
        Target { root, hwnd, thread: 0, pid: 0, screen: (0, 0), local: (0, 0) }
    }

    #[test]
    fn independent_windows_overlap_and_one_window_preserves_order() {
        let gate = Barrier::new(2);
        let order = Mutex::new(Vec::new());
        let points = [target(1, 1), target(1, 2), target(2, 3)];
        let sent = lanes(&points, |t| {
            if t.hwnd != 2 {
                gate.wait();
            }
            order.lock().unwrap().push(t.hwnd);
            true
        });
        assert_eq!(sent, [1, 2, 3]);
        let order = order.into_inner().unwrap();
        assert!(order.iter().position(|&h| h == 1) < order.iter().position(|&h| h == 2));
    }

    // Exercise the actual Win32 transport on private, invisible windows. Never target
    // anything found on the user's desktop in this test.
    #[test]
    fn native_messages_reach_two_hidden_windows_without_a_cursor() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        use windows::Win32::Foundation::LRESULT;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::core::w;
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe {
                if m == WM_LBUTTONDOWN || m == WM_LBUTTONUP {
                    let old = GetWindowLongPtrW(h, GWLP_USERDATA);
                    SetWindowLongPtrW(h, GWLP_USERDATA, old * 10 + if m == WM_LBUTTONDOWN { 1 } else { 2 });
                    return LRESULT(0);
                }
                DefWindowProcW(h, m, w, l)
            }
        }
        let module = unsafe { GetModuleHandleW(None).unwrap() };
        let class = w!("fish-skydive-hidden-click-test");
        unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: module.into(),
                lpszClassName: class,
                ..Default::default()
            });
        }
        let make = || {
            let (tx, rx) = channel();
            let handle = thread::spawn(move || unsafe {
                let module = GetModuleHandleW(None).unwrap();
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("fish-skydive-hidden-click-test"),
                    w!("test"),
                    WS_POPUP,
                    0,
                    0,
                    100,
                    100,
                    None,
                    None,
                    Some(module.into()),
                    None,
                )
                .unwrap();
                let mut t = target(hwnd.0 as usize, hwnd.0 as usize);
                t.local = (30, 50);
                t.thread = GetWindowThreadProcessId(hwnd, Some(&mut t.pid));
                tx.send(t).unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() && msg.message != WM_APP {
                    DispatchMessageW(&msg);
                }
                let code = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
                DestroyWindow(hwnd).unwrap();
                code
            });
            (rx.recv_timeout(Duration::from_secs(3)).unwrap(), handle)
        };
        let (first, a) = make();
        let (second, b) = make();
        let sent = lanes(&[first, second, first], deliver);
        for t in [first, second] {
            unsafe { PostMessageW(Some(HWND(t.hwnd as _)), WM_APP, WPARAM(0), LPARAM(0)).unwrap() };
        }
        assert_eq!((a.join().unwrap(), b.join().unwrap()), (1212, 12));
        assert_eq!(sent, [1, 2, 3]);
    }

    #[test]
    fn parallel_windows_delivers_clicks_and_text_to_two_windows_concurrently() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        use windows::Win32::Foundation::LRESULT;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::core::w;

        static CAPTURED: Mutex<Vec<(usize, u32, usize)>> = Mutex::new(Vec::new());

        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            if matches!(m, WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_CHAR | WM_MOUSEWHEEL) {
                CAPTURED.lock().unwrap().push((h.0 as usize, m, w.0));
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(h, m, w, l) }
        }

        let module = unsafe { GetModuleHandleW(None).unwrap() };
        let class = w!("fish-skydive-parallel-op-test");
        unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: module.into(),
                lpszClassName: class,
                ..Default::default()
            });
        }
        let make = || {
            let (tx, rx) = channel();
            let handle = thread::spawn(move || unsafe {
                let module = GetModuleHandleW(None).unwrap();
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("fish-skydive-parallel-op-test"),
                    w!("test"),
                    WS_POPUP,
                    0,
                    0,
                    120,
                    120,
                    None,
                    None,
                    Some(module.into()),
                    None,
                )
                .unwrap();
                let mut t = target(hwnd.0 as usize, hwnd.0 as usize);
                t.local = (20, 20);
                t.thread = GetWindowThreadProcessId(hwnd, Some(&mut t.pid));
                tx.send(t).unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() && msg.message != WM_APP {
                    DispatchMessageW(&msg);
                }
                DestroyWindow(hwnd).unwrap();
            });
            (rx.recv_timeout(Duration::from_secs(3)).unwrap(), handle)
        };

        CAPTURED.lock().unwrap().clear();
        let (w1, h1) = make();
        let (w2, h2) = make();
        let op1 = WindowOp::TypeText { x: 20, y: 20, text: "AB".into() };
        let op2 = WindowOp::RightClick { x: 20, y: 20 };
        let op3 = WindowOp::Scroll { x: 20, y: 20, down: true, notches: 2 };
        let items = vec![
            (LaneKey::Window(w1.root), 1, Planned::Window(w1, &op1)),
            (LaneKey::Window(w2.root), 2, Planned::Window(w2, &op2)),
            (LaneKey::Window(w2.root), 3, Planned::Window(w2, &op3)),
        ];
        let sent = run_planned(items, deliver_op, |_| true);
        for t in [w1, w2] {
            unsafe { PostMessageW(Some(HWND(t.hwnd as _)), WM_APP, WPARAM(0), LPARAM(0)).unwrap() };
        }
        h1.join().unwrap();
        h2.join().unwrap();
        assert_eq!(sent, [1, 2, 3]);
        let evs = CAPTURED.lock().unwrap();
        let w1_chars: Vec<usize> = evs.iter().filter(|e| e.0 == w1.hwnd && e.1 == WM_CHAR).map(|e| e.2).collect();
        assert_eq!(w1_chars, vec!['A' as usize, 'B' as usize]);
        assert!(evs.iter().any(|e| e.0 == w2.hwnd && e.1 == WM_RBUTTONDOWN));
        assert_eq!(evs.iter().filter(|e| e.0 == w2.hwnd && e.1 == WM_MOUSEWHEEL).count(), 2);
    }

    #[test]
    fn no_replay_after_partial_delivery() {
        let points = [target(1, 1), target(1, 2), target(2, 3), target(1, 4)];
        assert_eq!(lanes(&points, |t| t.hwnd != 2), [1, 3]);
        assert!(batch(&[], |_| true).is_none());
        assert!(execute_parallel(&[], |_| true).is_none());
    }
}
