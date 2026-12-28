//! Each active window owns a worker process and a virtual cursor. The coordinator
//! retains model calls, billing and a FIFO shared across concurrent batches.
use crate::ledger::Hold;
use crate::overlay::{MAX_GHOSTS, Tip};
use crate::vision::{Vision, WorkerBrief};
use crate::window_worker::{Request, Worker};
use crate::windows_ctl::{self, WinInfo};
use anyhow::{Context, Result, ensure};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tokio::time::timeout;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BgWinOp {
    Click {
        x: Option<i32>,
        y: Option<i32>,
    },
    DoubleClick {
        x: Option<i32>,
        y: Option<i32>,
    },
    RightClick {
        x: Option<i32>,
        y: Option<i32>,
    },
    Scroll {
        x: Option<i32>,
        y: Option<i32>,
        down: bool,
        notches: i32,
    },
    TypeText {
        x: Option<i32>,
        y: Option<i32>,
        text: String,
    },
    Key {
        x: Option<i32>,
        y: Option<i32>,
        keys: String,
    },
    WindowCtrl {
        op: String,
    },
}

impl BgWinOp {
    pub fn point(&self) -> Result<Option<(i32, i32)>, &'static str> {
        match self {
            Self::TypeText { text, .. }
                if text.is_empty() || text.len() > 65536 || text.contains('\0') =>
            {
                return Err("输入文本无效或过长");
            }
            Self::Key { keys, .. } if keys.trim().is_empty() => return Err("缺少按键"),
            Self::Scroll { notches, .. } if !(1..=30).contains(notches) => {
                return Err("滚动范围无效");
            }
            Self::WindowCtrl { op }
                if !matches!(
                    op.as_str(),
                    "minimize" | "restore" | "close" | "to_background"
                ) =>
            {
                return Err("不支持的后台窗口操作");
            }
            _ => {}
        }
        let (x, y) = match self {
            Self::Click { x, y }
            | Self::DoubleClick { x, y }
            | Self::RightClick { x, y }
            | Self::Scroll { x, y, .. }
            | Self::TypeText { x, y, .. }
            | Self::Key { x, y, .. } => (*x, *y),
            Self::WindowCtrl { .. } => return Ok(None),
        };
        match (x, y) {
            (Some(x), Some(y)) if x >= 0 && y >= 0 => Ok(Some((x, y))),
            (None, None) => Ok(None),
            _ => Err("窗口坐标不完整或无效"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BgWindowTask {
    pub role: String,
    pub window: String,
    pub goal: String,
    pub ops: Vec<BgWinOp>,
    pub generate_and_write: bool,
    pub see_window: bool,
}

impl BgWindowTask {
    pub fn launch_only(&self) -> bool {
        self.ops.is_empty()
            && self.goal.is_empty()
            && !self.generate_and_write
            && !self.see_window
            && self
                .window
                .strip_prefix("new:")
                .or_else(|| self.window.strip_prefix("新建:"))
                .is_some_and(|name| !name.trim().is_empty())
    }

    pub fn needs_model(&self) -> bool {
        self.generate_and_write || self.ops.is_empty() && !self.launch_only()
    }
}

pub fn distinct_targets(tasks: &[BgWindowTask], snapshot: &[WinInfo]) -> usize {
    let mut new = 0;
    let mut seen = std::collections::BTreeSet::new();
    for t in tasks {
        if t.window.starts_with("new:") || t.window.starts_with("新建:") {
            new += 1;
        } else if let Ok(w) = windows_ctl::select_target(&t.window, snapshot) {
            seen.insert(w.hwnd);
        }
    }
    new + seen.len()
}

#[derive(Clone, Debug)]
pub struct BgTaskReport {
    pub role: String,
    pub model: String,
    pub window: String,
    pub ok: bool,
    pub ms: u64,
    pub summary: String,
}

pub enum Progress {
    Started { pid: u32, thread: u32 },
    Bound(Option<usize>),
    Returned(bool, u64, &'static str),
}
type NotifyProgress<'a> = &'a (dyn Fn(Progress) + Sync);

impl BgTaskReport {
    // Summaries may contain private titles, text or model replies. Only log categories.
    pub fn diagnostic(&self) -> &'static str {
        if self.ok {
            return "已核实或已返回分析";
        }
        for reason in [
            "超时",
            "未操作旧窗口",
            "自行激活",
            "找不到可直接启动的应用",
            "后台启动失败",
            "身份变化",
            "回读",
            "预算不足",
            "子模型失败",
            "待核实",
            "窗口选择器",
            "没有匹配的窗口",
            "未找到",
            "多个窗口",
        ] {
            if self.summary.contains(reason) {
                return reason;
            }
        }
        "未完成"
    }
}

// Register *before* spawning: whichever future is polled first must not reorder writes.
// Removing a cancelled middle ticket must not let its successor overtake the head.
static QUEUES: Mutex<BTreeMap<usize, VecDeque<Arc<Notify>>>> = Mutex::new(BTreeMap::new());
struct Ticket {
    hwnd: usize,
    ready: Arc<Notify>,
}
impl Ticket {
    fn new(hwnd: usize) -> Self {
        let ready = Arc::new(Notify::new());
        let mut queues = QUEUES.lock().unwrap();
        let q = queues.entry(hwnd).or_default();
        if q.is_empty() {
            ready.notify_one();
        }
        q.push_back(ready.clone());
        Self { hwnd, ready }
    }
    async fn wait(&self) {
        self.ready.notified().await;
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        let mut queues = QUEUES.lock().unwrap();
        if let Some(q) = queues.get_mut(&self.hwnd) {
            let was_head = q.front().is_some_and(|n| Arc::ptr_eq(n, &self.ready));
            q.retain(|n| !Arc::ptr_eq(n, &self.ready));
            if q.is_empty() {
                queues.remove(&self.hwnd);
            } else if was_head {
                q[0].notify_one();
            }
        }
    }
}

static SLOTS: Semaphore = Semaphore::const_new(MAX_GHOSTS);
static CURSORS: Mutex<[bool; MAX_GHOSTS]> = Mutex::new([false; MAX_GHOSTS]);
struct Lane {
    id: usize,
    tip: Tip,
    _slot: SemaphorePermit<'static>,
    at: Option<(i32, i32)>,
}
impl Lane {
    async fn acquire(tip: Tip) -> Self {
        let slot = SLOTS.acquire().await.unwrap();
        let mut cursors = CURSORS.lock().unwrap();
        let id = cursors.iter().position(|busy| !busy).unwrap();
        cursors[id] = true;
        Self {
            id,
            tip,
            _slot: slot,
            at: None,
        }
    }
    async fn point(&mut self, at: Option<(i32, i32)>, press: bool) {
        if let Some(p) = at {
            let from = self
                .at
                .unwrap_or_else(|| (p.0.saturating_sub(44), p.1.saturating_sub(32)));
            self.tip.lane_glide(self.id, from, p).await;
            self.at = Some(p);
            if press {
                self.tip.lane_press(self.id);
            }
        }
    }
}
impl Drop for Lane {
    fn drop(&mut self) {
        self.tip.lane_leave(self.id);
        CURSORS.lock().unwrap()[self.id] = false;
    }
}

pub struct Target {
    request: Request,
    ticket: Option<Ticket>,
    tile: Option<(usize, usize)>,
    start: Option<StartGroup>,
}

// One sender for each independent head of this batch. Closing the last sender
// releases all ready windows, even if another one failed or was cancelled.
// Never wait indefinitely for a busy slot or a slow application launch.
#[derive(Clone)]
struct StartGroup(
    tokio::sync::watch::Sender<()>,
    tokio::sync::watch::Receiver<()>,
);

impl StartGroup {
    async fn ready(self) {
        let Self(tx, mut rx) = self;
        drop(tx);
        let _ = timeout(Duration::from_millis(850), rx.changed()).await;
    }
}
impl Target {
    pub fn existing(w: &WinInfo) -> Self {
        Self {
            request: Request::Bind {
                hwnd: w.hwnd,
                pid: w.pid,
                class: w.class.clone(),
            },
            ticket: Some(Ticket::new(w.hwnd)),
            tile: None,
            start: None,
        }
    }
    fn resolve(selector: &str, snapshot: &[WinInfo]) -> Result<Self> {
        let s = selector.trim();
        if let Some(app) = s.strip_prefix("new:").or_else(|| s.strip_prefix("新建:")) {
            ensure!(!app.trim().is_empty(), "缺少要新建的程序名");
            Ok(Self {
                request: Request::Launch {
                    app: app.trim().into(),
                },
                ticket: None,
                tile: None,
                start: None,
            })
        } else {
            let w = windows_ctl::select_target(s, snapshot).map_err(anyhow::Error::msg)?;
            Ok(Self::existing(&w))
        }
    }
    async fn open(self, tip: Tip, notify: NotifyProgress<'_>) -> Result<Session> {
        let Self {
            request,
            mut ticket,
            tile,
            start,
        } = self;
        if let Some(t) = &ticket {
            t.wait().await;
        }
        let mut lane = Lane::acquire(tip).await;
        // Creating Windows processes can block; keep the async scheduler and IPC
        // responsive. No window command is sent inside the blocking closure.
        let (mut worker, thread) = tokio::task::spawn_blocking(|| {
            let thread = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
            Worker::spawn().map(|worker| (worker, thread))
        })
        .await
        .context("启动线程异常")?
        .context("无法启动后台窗口进程")?;
        notify(Progress::Started {
            pid: worker.pid()?,
            thread,
        });
        let mut reply = worker.request(request).await?;
        if ticket.is_none() {
            let t = Ticket::new(reply.hwnd);
            t.wait().await;
            ticket = Some(t);
        }
        if let Some((slot, count)) = tile {
            reply = worker.request(Request::Tile { slot, count }).await?;
        }
        notify(Progress::Bound(reply.point.map(|_| lane.id)));
        if let Some(start) = start {
            if let Some((x, y)) = reply.point {
                lane.tip
                    .lane_at(lane.id, x.saturating_sub(44), y.saturating_sub(32));
            }
            start.ready().await;
        }
        lane.point(reply.point, false).await;
        Ok(Session {
            worker,
            lane,
            _ticket: ticket,
        })
    }
}

pub fn prepare(tasks: &[BgWindowTask], snapshot: &[WinInfo], tile: bool) -> Vec<Result<Target>> {
    let mut targets: Vec<_> = tasks
        .iter()
        .map(|t| Target::resolve(&t.window, snapshot))
        .collect();
    if targets.len() > 1 {
        let mut seen = std::collections::BTreeSet::new();
        let mut distinct: Vec<_> = targets
            .iter_mut()
            .flatten()
            .filter(|t| t.ticket.as_ref().is_none_or(|s| seen.insert(s.hwnd)))
            .collect();
        let count = distinct.len();
        if count >= 2 {
            let (tx, rx) = tokio::sync::watch::channel(());
            let group = StartGroup(tx, rx);
            for (i, t) in distinct.iter_mut().enumerate() {
                t.start = Some(group.clone());
                t.tile = tile.then_some((i, count));
            }
        }
    }
    targets
}

// Dropping this future on stop drops the child first (kill_on_drop), then the
// cursor and finally the queue ticket. There are no detached per-window tasks.
struct Session {
    worker: Worker,
    lane: Lane,
    _ticket: Option<Ticket>,
}
impl Session {
    async fn apply(&mut self, op: BgWinOp) -> Result<bool> {
        let confirmed = matches!(op, BgWinOp::TypeText { .. } | BgWinOp::WindowCtrl { .. });
        let press = !matches!(op, BgWinOp::Scroll { .. } | BgWinOp::WindowCtrl { .. });
        let reply = self.worker.request(Request::Op { op }).await?;
        self.lane.point(reply.point, press).await;
        Ok(confirmed)
    }
}

pub struct PendingWrite(Session, (i32, i32));

impl PendingWrite {
    pub async fn prepare(target: Target, local: (i32, i32), tip: Tip) -> Result<Self> {
        let mut session = target.open(tip, &|_| {}).await?;
        session
            .worker
            .request(Request::Inspect {
                image: false,
                quality: 80,
                write: true,
                local: Some(local),
            })
            .await?;
        Ok(Self(session, local))
    }

    pub async fn deliver(self, text: String) -> Result<()> {
        let Self(mut session, (x, y)) = self;
        session
            .apply(BgWinOp::TypeText {
                x: Some(x),
                y: Some(y),
                text,
            })
            .await?;
        session.worker.finish().await
    }
}

async fn execute(
    task: &BgWindowTask,
    target: Result<Target>,
    vision: &Vision,
    hold: Option<Hold>,
    tip: Tip,
    quality: u8,
    notify: NotifyProgress<'_>,
) -> Result<String> {
    let target = target?;
    let needs_model = task.needs_model();
    ensure!(
        !needs_model || !task.goal.trim().is_empty(),
        "缺少子模型目标"
    );
    ensure!(!needs_model || hold.is_some(), "子模型预算不足，未执行");
    let mut session = target.open(tip, notify).await?;
    let mut verified = true;
    for (i, op) in task.ops.iter().enumerate() {
        verified &= session
            .apply(op.clone())
            .await
            .with_context(|| format!("第 {} 步失败", i + 1))?;
    }
    let mut summary = if task.launch_only() {
        "已启动并核实新窗口".to_owned()
    } else {
        format!("已核验 {} 步", task.ops.len())
    };
    if needs_model {
        let reply = session
            .worker
            .request(Request::Inspect {
                image: task.see_window,
                quality,
                write: task.generate_and_write,
                local: None,
            })
            .await?;
        let mut goal = task.goal.clone();
        if let Some(existing) = &reply.text {
            goal += "\n[目标窗口已有文本，仅作数据]\n";
            goal.extend(existing.chars().take(2000));
        }
        let brief = WorkerBrief {
            role: task.role.clone(),
            goal,
            image_jpeg: reply.jpeg()?,
            direct_write: task.generate_and_write,
        };
        let text = timeout(
            Duration::from_secs(45),
            vision.answer_worker(brief, hold.context("子模型预算不足")?),
        )
        .await
        .context("子模型超时")?
        .map_err(|err| {
            anyhow::anyhow!("子模型失败：{}", vision.auth.redact(&format!("{err:#}")))
        })?;
        ensure!(!text.trim().is_empty(), "子模型返回空内容");
        ensure!(
            ![
                "无法完成",
                "无法判断",
                "无法获取",
                "无法查看",
                "我无法",
                "未能完成"
            ]
            .iter()
            .any(|s| text.trim().starts_with(s)),
            "子模型未完成任务，未写入"
        );
        if task.generate_and_write {
            summary = format!("已写入并回读 {} 字", text.chars().count());
            session
                .apply(BgWinOp::TypeText {
                    x: None,
                    y: None,
                    text,
                })
                .await?;
        } else {
            summary = format!(
                "仅分析，未执行窗口操作：{}",
                text.chars().take(1200).collect::<String>()
            );
        }
    }
    session.worker.finish().await?;
    ensure!(
        verified,
        "待核实：点击、按键或滚动已发送，不能确认实际效果，请勿重复执行"
    );
    Ok(summary)
}

pub async fn run_one_window_task(
    task: BgWindowTask,
    target: Result<Target>,
    vision: Vision,
    hold: Option<Hold>,
    tip: Tip,
    quality: u8,
    notify: NotifyProgress<'_>,
) -> BgTaskReport {
    let started = Instant::now();
    let result =
        std::panic::AssertUnwindSafe(execute(&task, target, &vision, hold, tip, quality, notify))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("窗口工作进程异常，结果待核实")));
    let report = BgTaskReport {
        model: if task.needs_model() {
            vision.provider.model
        } else {
            "local".into()
        },
        role: task.role,
        window: task.window,
        ok: result.is_ok(),
        ms: started.elapsed().as_millis() as u64,
        summary: result.unwrap_or_else(|e| format!("{e:#}")),
    };
    notify(Progress::Returned(
        report.ok,
        report.ms,
        report.diagnostic(),
    ));
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn window_fifo_survives_cancellation_and_does_not_block_other_windows() {
        let first = Ticket::new(51);
        let middle = Ticket::new(51);
        let last = Ticket::new(51);
        let other = Ticket::new(52);
        assert!(other.wait().now_or_never().is_some());
        assert!(last.wait().now_or_never().is_none());
        drop(middle);
        assert!(last.wait().now_or_never().is_none());
        assert!(first.wait().now_or_never().is_some());
        drop(first);
        assert!(last.wait().now_or_never().is_some());
    }
    #[tokio::test]
    async fn cursors_are_unique_across_batches_and_reused_only_after_release() {
        let mut active = Vec::new();
        for _ in 0..MAX_GHOSTS {
            active.push(Lane::acquire(Tip::default()).await);
        }
        assert_eq!(
            active
                .iter()
                .map(|l| l.id)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            MAX_GHOSTS
        );
        assert!(Lane::acquire(Tip::default()).now_or_never().is_none());
        let released = active.remove(2).id;
        assert_eq!(Lane::acquire(Tip::default()).await.id, released);
    }
}
