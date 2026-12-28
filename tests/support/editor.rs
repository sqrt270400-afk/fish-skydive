use serde_json::{Value, json};
use std::cell::Cell;
use std::sync::{Once, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const TIMEOUT: Duration = Duration::from_secs(5);
const CLASS: PCWSTR = w!("fish-skydive-worker-test");

// Observe only this fixture's activation, including a transient focus grab. The
// user is free to switch between unrelated foreground windows during the test.
thread_local! { static ACTIVATED: Cell<bool> = const { Cell::new(false) }; }

extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_SETFOCUS
        || (msg == WM_ACTIVATE && wp.0 & 0xffff != 0)
        || (msg == WM_COMMAND && (wp.0 >> 16) as u32 == EN_SETFOCUS)
    {
        ACTIVATED.set(true);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

pub struct Editor {
    pub root: usize,
    owner: Option<JoinHandle<(String, bool)>>,
}

impl Editor {
    pub fn new() -> Self {
        static REGISTER: Once = Once::new();
        let (tx, rx) = mpsc::channel();
        let owner = thread::spawn(move || unsafe {
            let module = GetModuleHandleW(None).unwrap();
            REGISTER.call_once(|| {
                let atom = RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(host_proc),
                    hInstance: module.into(),
                    lpszClassName: CLASS,
                    ..Default::default()
                });
                assert_ne!(atom, 0);
            });
            let root = CreateWindowExW(
                WS_EX_NOACTIVATE,
                CLASS,
                w!("background test"),
                WS_POPUP,
                -4000,
                0,
                300,
                180,
                None,
                None,
                Some(module.into()),
                None,
            )
            .unwrap();
            let edit = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!(""),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_MULTILINE as u32),
                10,
                10,
                280,
                160,
                Some(root),
                None,
                Some(module.into()),
                None,
            )
            .unwrap();
            tx.send(root.0 as usize).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 && msg.message != WM_APP {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // Independent evidence: don't accept a worker echoing the request.
            let mut buf = [0u16; 256];
            let n = GetWindowTextW(edit, &mut buf) as usize;
            DestroyWindow(root).unwrap();
            (String::from_utf16(&buf[..n]).unwrap(), ACTIVATED.get())
        });
        Self {
            root: rx.recv_timeout(TIMEOUT).expect("editor startup"),
            owner: Some(owner),
        }
    }

    pub fn bind(&self, pid: u32) -> Value {
        let class = unsafe { CLASS.to_string() }.unwrap();
        json!({"cmd":"bind", "hwnd":self.root, "pid":pid, "class":class})
    }

    fn stop(&mut self) -> Option<(String, bool)> {
        let owner = self.owner.take()?;
        unsafe { PostMessageW(Some(HWND(self.root as _)), WM_APP, WPARAM(0), LPARAM(0)) }.ok()?;
        owner.join().ok()
    }

    pub fn check(mut self, expected: &str) {
        let (text, activated) = self.stop().expect("editor shutdown");
        assert!(!activated, "background editor took focus");
        assert_eq!(text.replace("\r\n", "\n"), expected);
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
