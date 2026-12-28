# 后台窗口与可靠完成判定 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 用户收起悬浮窗后仍可并行执行指令，未执行、未核实和失败均不冒充成功。

**Architecture:** 主进程保留会话、模型、预算、光标和调度；每个活动窗口使用同一 EXE 的工作子进程，经匿名管道接收窗口操作，回传观测和回执。每个窗口串行，不同窗口共享有界光标池。

**Tech Stack:** Rust 2024、Tokio、serde、Win32，使用现有依赖。

**Spec:** 用户在会话中确认：遮挡和托盘下继续，独立子进程和虚拟光标，不抢鼠标，同窗口排队；读回核对，失败和待核实可见；拦截空完成；可停止；退出清理，备份并替换 EXE。

## Global Constraints

保持原有设置、密钥、确认机制与模拟模式；无真实用户窗口输入测试，不自动重放未核实的操作。

## Review Focus

- 同一轮 detach 后跟 done、迟到回执和新指令。
- 空回执、模型预算不足、子进程异常和挂起。
- 并行批次争用同窗口、编号随前台切换漂移。
- 编辑器忽略消息、原文已存在、换行、坐标越界。
- 显式停止和退出，旧任务不继续输入。

### Task 1: 完成判定和汇总

- [x] 在 `src/agent_tests.rs` 验证 `assert!(r.a.task.finished.is_none())`，含裸 done、后台刚启动、漏回执及失败；`cargo test --locked --offline completion_guard` 先失败。
- [x] 在 `src/agent.rs` 修复 `fn finish(&mut self)` 的调用条件、`on_bg_batch_done` 的所属任务/数量/结果校验、悬浮窗提示和停止路径。重复检查后仍无证据则提示而非无限重试；更新实际运行和内置提示。
- [x] 重跑上述测试并核对已有用例。

### Task 2: 窗口进程和光标

- [x] 通过 `src/windows_ctl.rs` 和 `tests/background_process.rs` 的私有窗口测试验证越界拒绝、双进程写入回读、无效 PID 拒绝及关闭管道；先看失败。
- [x] 在 `src/bg_runner.rs`、`src/main.rs`、`src/window_worker.rs`、`src/windows_ctl.rs` 和 `src/agent.rs` 接入 `window_worker::run()`、窗口绑定、排队、超时回收和独立光标；`src/action.rs` 严格解析参数。
- [x] `cargo test --locked --offline` 应无新增失败；复核生命周期和并发顺序。

### Task 3: 交付

- [x] `cargo build --locked --offline --release`，检查退出码和测试版/发布版工作进程；复核差异，备份旧程序后复制，校验哈希及 `--help`。
