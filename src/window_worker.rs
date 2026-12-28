//! Private, line-framed pipe between the coordinator and one disposable window process.
//! Only the coordinator talks to the model. Workers never load application settings or keys.
use crate::bg_runner::BgWinOp;
use crate::windows_ctl::{self as ctl, Click};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Read, Write};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const MAX_REQUEST: u64 = 512 * 1024;
const MAX_REPLY: u64 = 8 * 1024 * 1024;
const WATCH: &str = "FISH_SKYDIVE_WORKER_PARENT";

#[derive(Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Bind {
        hwnd: usize,
        pid: u32,
        class: String,
    },
    Launch {
        app: String,
    },
    Tile {
        slot: usize,
        count: usize,
    },
    Inspect {
        image: bool,
        quality: u8,
        #[serde(default)]
        write: bool,
        #[serde(default)]
        local: Option<(i32, i32)>,
    },
    Op {
        op: BgWinOp,
    },
}

#[derive(Serialize, Deserialize, Default)]
pub struct Reply {
    pub ok: bool,
    pub pid: u32,
    pub error: Option<String>,
    pub hwnd: usize,
    pub point: Option<(i32, i32)>,
    pub text: Option<String>,
    jpeg: Option<String>,
}

impl Reply {
    pub fn jpeg(&self) -> Result<Option<Vec<u8>>> {
        self.jpeg
            .as_ref()
            .map(|s| STANDARD.decode(s))
            .transpose()
            .context("窗口截图回执无效")
    }
}

struct Binding {
    hwnd: usize,
    pid: u32,
    class: String,
    inspected: Option<ctl::EditSnapshot>,
}
impl Binding {
    fn check(&self) -> Result<HWND> {
        ensure!(
            self.pid != std::process::id() && ctl::matches_target(self.hwnd, self.pid, &self.class),
            "目标窗口已关闭或身份变化"
        );
        Ok(HWND(self.hwnd as _))
    }
}

fn center(root: HWND) -> Option<(i32, i32)> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(root, &mut r) }.ok()?;
    Some((r.left.midpoint(r.right), r.top.midpoint(r.bottom)))
}

fn tile(root: HWND, slot: usize, count: usize) -> Result<()> {
    ensure!((2..=8).contains(&count) && slot < count, "平铺参数无效");
    let mut r = RECT::default();
    unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut r).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }?;
    let cols = if count <= 4 {
        2
    } else if count <= 6 {
        3
    } else {
        4
    };
    let w = (r.right - r.left) / cols as i32;
    let h = (r.bottom - r.top) / count.div_ceil(cols) as i32;
    let x = r.left + (slot % cols) as i32 * w;
    let y = r.top + (slot / cols) as i32 * h;
    ensure!(
        !unsafe { IsIconic(root) }.as_bool() && !unsafe { IsZoomed(root) }.as_bool(),
        "平铺需要普通大小的窗口"
    );
    unsafe { SetWindowPos(root, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE) }?;
    unsafe { GetWindowRect(root, &mut r) }?;
    ensure!(
        (r.left, r.top, r.right, r.bottom) == (x, y, x + w, y + h),
        "待核实：窗口未接受指定平铺尺寸"
    );
    Ok(())
}

fn handle(bound: &mut Option<Binding>, request: Request) -> Result<Reply> {
    let mut out = Reply {
        ok: true,
        pid: std::process::id(),
        ..Reply::default()
    };
    match &request {
        Request::Bind { hwnd, pid, class } => {
            ensure!(bound.is_none(), "禁止切换目标窗口");
            *bound = Some(Binding {
                hwnd: *hwnd,
                pid: *pid,
                class: class.clone(),
                inspected: None,
            });
        }
        Request::Launch { app } => {
            ensure!(bound.is_none(), "已绑定窗口");
            let info = ctl::launch_target(app).map_err(anyhow::Error::msg)?;
            *bound = Some(Binding {
                hwnd: info.hwnd,
                pid: info.pid,
                class: info.class,
                inspected: None,
            });
        }
        _ if bound.is_none() => bail!("窗口尚未绑定"),
        _ => {}
    }
    let b = bound.as_mut().context("缺少目标窗口")?;
    let root = b.check()?;
    out.hwnd = b.hwnd;
    out.point = center(root);
    match request {
        Request::Tile { slot, count } => {
            tile(root, slot, count)?;
            out.point = center(root);
        }
        Request::Inspect {
            image,
            quality,
            write,
            local,
        } => {
            let snapshot = ctl::edit_snapshot(root, local);
            b.inspected = if write {
                Some(snapshot.map_err(anyhow::Error::msg)?)
            } else {
                snapshot.ok()
            };
            out.text = match &b.inspected {
                Some(editor) => Some(editor.text().to_owned()),
                None => ctl::bg_read_text(root),
            };
            ensure!(
                image || out.text.is_some(),
                "未获取目标正文或截图，不能分析窗口"
            );
            if image {
                let frame = ctl::capture_window(b.check()?).context("离屏截图不可用")?;
                let (jpeg, _, _) = frame.jpeg(quality, 540)?;
                out.jpeg = Some(STANDARD.encode(jpeg));
            }
            b.check()?;
        }
        Request::Op { op } => {
            let point = op.point().map_err(anyhow::Error::msg)?;
            if let Some((_, _, pt)) =
                ctl::find_target_child(root, point, matches!(op, BgWinOp::TypeText { .. }))
            {
                out.point = Some(pt);
            }
            b.check()?;
            match &op {
                BgWinOp::Click { .. } => ctl::bg_click(root, point, Click::Left),
                BgWinOp::DoubleClick { .. } => ctl::bg_click(root, point, Click::Double),
                BgWinOp::RightClick { .. } => ctl::bg_click(root, point, Click::Right),
                BgWinOp::Scroll { down, notches, .. } => {
                    ctl::bg_scroll(root, point, *down, *notches).map(drop)
                }
                BgWinOp::TypeText { text, .. } => match b.inspected.take() {
                    Some(snapshot) => ctl::bg_type_text_checked(root, point, text, Some(&snapshot)),
                    None => ctl::bg_type_text(root, point, text),
                }
                .map(drop),
                BgWinOp::Key { keys, .. } => ctl::bg_key(root, point, keys).map(drop),
                BgWinOp::WindowCtrl { op } => ctl::bg_window_ctrl(root, op),
            }
            .map_err(anyhow::Error::msg)?;
        }
        _ => {}
    }
    Ok(out)
}

/// No Tokio pool, console attachment, logging or tray UI in a child. A parent death
/// must also stop a worker stuck inside a third-party window's synchronous PrintWindow.
pub fn run() -> Result<()> {
    if let Some(pid) = std::env::var_os(WATCH) {
        let pid = pid.to_string_lossy().parse::<u32>()?;
        let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }?.0 as usize;
        std::thread::spawn(move || {
            unsafe {
                WaitForSingleObject(windows::Win32::Foundation::HANDLE(parent as _), INFINITE);
            }
            std::process::exit(1);
        });
    }
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let mut bound = None;
    loop {
        let mut line = String::new();
        if input.by_ref().take(MAX_REQUEST).read_line(&mut line)? == 0 {
            break;
        }
        ensure!(line.ends_with('\n'), "请求过大或不完整");
        let result = serde_json::from_str(&line)
            .map_err(anyhow::Error::from)
            .and_then(|req| handle(&mut bound, req));
        let reply = result.unwrap_or_else(|err| Reply {
            pid: std::process::id(),
            error: Some(err.to_string()),
            ..Reply::default()
        });
        serde_json::to_writer(&mut output, &reply)?;
        output.write_all(b"\n")?;
        output.flush()?;
        if !reply.ok {
            break;
        }
    }
    Ok(())
}

pub struct Worker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    bound: Option<usize>,
}

impl Worker {
    pub fn pid(&self) -> Result<u32> {
        self.child.id().context("后台窗口进程已经退出")
    }

    pub fn spawn() -> Result<Self> {
        #[cfg(not(test))]
        let exe = std::env::current_exe()?;
        #[cfg(test)]
        let exe = std::env::var_os("FISH_WORKER_EXE")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .context("未指定测试工作进程")?;
        let mut child = Command::new(exe)
            .arg("--window-worker")
            .env(WATCH, std::process::id().to_string())
            .creation_flags(CREATE_NO_WINDOW.0)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            stdin: child.stdin.take().context("未建立指令管道")?,
            stdout: BufReader::new(child.stdout.take().context("未建立回执管道")?),
            child,
            bound: None,
        })
    }

    pub async fn request(&mut self, req: Request) -> Result<Reply> {
        let mut data = serde_json::to_vec(&req)?;
        data.push(b'\n');
        ensure!(data.len() <= MAX_REQUEST as usize, "后台请求过长");
        let mut line = String::new();
        timeout(Duration::from_secs(15), async {
            self.stdin.write_all(&data).await?;
            self.stdin.flush().await?;
            (&mut self.stdout)
                .take(MAX_REPLY)
                .read_line(&mut line)
                .await
        })
        .await
        .context("待核实：窗口进程超时，未重试")?
        .context("待核实：窗口进程通信中断")?;
        ensure!(line.ends_with('\n'), "待核实：窗口进程退出或回执不完整");
        let reply: Reply = serde_json::from_str(&line).context("窗口回执无法解析")?;
        ensure!(Some(reply.pid) == self.child.id(), "窗口进程身份不符");
        ensure!(
            reply.ok,
            "{}",
            reply.error.as_deref().unwrap_or("窗口操作失败")
        );
        if let Request::Bind { hwnd, .. } = req {
            self.bound = Some(hwnd);
        }
        ensure!(
            reply.hwnd != 0 && *self.bound.get_or_insert(reply.hwnd) == reply.hwnd,
            "窗口回执与绑定不符"
        );
        Ok(reply)
    }

    pub async fn finish(mut self) -> Result<()> {
        drop(self.stdin);
        let status = timeout(Duration::from_secs(3), self.child.wait())
            .await
            .context("待核实：窗口进程未按时退出")??;
        ensure!(status.success(), "待核实：窗口进程意外结束 {status}");
        Ok(())
    }
}
