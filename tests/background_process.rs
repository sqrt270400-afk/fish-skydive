#![cfg(windows)]

use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{self, Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[path = "support/editor.rs"]
mod editor;
use editor::Editor;

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize)]
struct Reply {
    ok: bool,
    pid: u32,
    error: Option<String>,
    text: Option<String>,
}

struct Worker {
    child: Child,
    lines: mpsc::Receiver<io::Result<String>>,
}

impl Worker {
    fn spawn() -> Self {
        Self::watching(process::id())
    }

    fn watching(parent: u32) -> Self {
        let exe = std::env::var_os("FISH_WORKER_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_fish-skydive").into());
        assert!(exe.is_absolute(), "FISH_WORKER_EXE must be absolute");
        let mut child = Command::new(exe)
            .arg("--window-worker")
            .env("FISH_SKYDIVE_WORKER_PARENT", parent.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::sync_channel(1);
        // Never block the test on a legacy binary that ignores the protocol.
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    fn send(&mut self, request: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{request}").unwrap();
    }

    fn receive(&self) -> Reply {
        let line = self
            .lines
            .recv_timeout(TIMEOUT)
            .expect("worker reply")
            .unwrap();
        let reply: Reply = serde_json::from_str(&line).expect("worker must return one JSON line");
        assert_eq!(reply.pid, self.child.id());
        reply
    }

    fn expect_ok(&self, expected_text: Option<&str>) {
        let reply = self.receive();
        assert!(reply.ok && reply.error.is_none(), "{reply:?}");
        let text = reply.text.map(|s| s.replace("\r\n", "\n"));
        assert_eq!(text.as_deref(), expected_text);
    }

    fn close(mut self) {
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "premature worker exit"
        );
        drop(self.child.stdin.take());
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "worker exited with {status}");
                break;
            }
            assert!(Instant::now() < deadline, "worker ignored stdin EOF");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn workers_write_to_distinct_background_editors_and_exit_on_eof() {
    let left = Editor::new();
    let right = Editor::new();
    let mut a = Worker::spawn();
    let mut b = Worker::spawn();
    assert_ne!(a.child.id(), b.child.id());
    assert_ne!(left.root, right.root);
    a.send(left.bind(process::id()));
    b.send(right.bind(process::id()));
    a.expect_ok(None);
    b.expect_ok(None);

    // Put both requests in flight before waiting for either acknowledgement.
    let type_text =
        |text: &str| json!({"cmd":"op", "op":{"type_text":{"x":null,"y":null,"text":text}}});
    let first = "左窗 🐟\n第二行";
    let second = "右窗 β\n另一个进程";
    a.send(type_text(first));
    b.send(type_text(second));
    a.expect_ok(None);
    b.expect_ok(None);

    let inspect = json!({"cmd":"inspect", "quality":80, "image":false});
    a.send(inspect.clone());
    b.send(inspect);
    a.expect_ok(Some(first));
    b.expect_ok(Some(second));
    a.close();
    b.close();
    left.check(first);
    right.check(second);
}

#[test]
fn eight_workers_keep_their_targets_when_one_editor_disappears() {
    let mut slots: Vec<_> = (0..8)
        .map(|i| {
            let editor = Editor::new();
            let mut worker = Worker::spawn();
            worker.send(editor.bind(process::id()));
            (Some(editor), worker, format!("独立窗口 {i} 🐟"))
        })
        .collect();
    let mut pids = std::collections::BTreeSet::new();
    for (_, worker, _) in &slots {
        assert!(pids.insert(worker.child.id()));
        worker.expect_ok(None);
    }
    // A stale target must fail locally; no worker may fall back to another editor.
    slots[3].0.take().unwrap().check("");
    for (_, worker, text) in &mut slots {
        worker.send(json!({"cmd":"op", "op":{"type_text":{"x":null,"y":null,"text":text}}}));
    }
    for (editor, mut worker, text) in slots {
        if let Some(editor) = editor {
            worker.expect_ok(None);
            worker.send(json!({"cmd":"inspect", "quality":80, "image":false}));
            worker.expect_ok(Some(&text));
            worker.close();
            editor.check(&text);
        } else {
            let receipt = worker.receive();
            assert!(!receipt.ok && receipt.error.is_some());
        }
    }
}

#[test]
fn worker_exits_on_parent_death_even_with_an_open_pipe() {
    let editor = Editor::new();
    let mut parent = Worker::spawn();
    let mut child = Worker::watching(parent.child.id());
    child.send(editor.bind(process::id()));
    child.expect_ok(None);
    parent.child.kill().unwrap();
    parent.child.wait().unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while child.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "orphaned worker");
        thread::sleep(Duration::from_millis(10));
    }
    editor.check("");
}

#[test]
fn worker_does_not_write_after_document_changes_during_generation() {
    let editor = Editor::new();
    let mut first = Worker::spawn();
    let mut other = Worker::spawn();
    for worker in [&mut first, &mut other] {
        worker.send(editor.bind(process::id()));
        worker.expect_ok(None);
    }
    first.send(json!({"cmd":"inspect", "image":false, "quality":80}));
    first.expect_ok(Some(""));
    let write =
        |text: &str| json!({"cmd":"op", "op":{"type_text":{"x":null,"y":null,"text":text}}});
    other.send(write("用户新内容"));
    other.expect_ok(None);
    other.close();
    first.send(write("不应写入"));
    let receipt = first.receive();
    assert!(!receipt.ok && receipt.error.is_some(), "{receipt:?}");
    editor.check("用户新内容");
}

#[test]
fn worker_rejects_a_real_window_with_the_wrong_owner_pid() {
    let editor = Editor::new();
    let mut worker = Worker::spawn();
    worker.send(editor.bind(worker.child.id()));
    let reply = worker.receive();
    assert!(!reply.ok && reply.text.is_none(), "{reply:?}");
    assert!(reply.error.is_some_and(|e| !e.trim().is_empty()));
    drop(worker);
    editor.check("");
}
