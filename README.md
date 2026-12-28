# fish-skydive

Windows 语音/文字桌面助手，使用 Rust 编写。界面支持置顶问答悬浮窗、托盘驻留、语音转写与屏幕标注；执行层支持受控的窗口操作和独立虚拟光标。

## 仓库范围

本仓库只保存源代码、默认配置模板、测试和模拟测试素材，不包含个人配置、凭据、日志、EXE、依赖缓存、编译产物、调试快照或开发过程记录。

- `src/`：应用源代码。
- `defaults/`：默认设置与提示词模板，不含个人密钥。
- `tests/`、`testdata/`：测试代码与模拟桌面素材。
- `build.rs`、`Cargo.toml`、`Cargo.lock`、`.cargo/config.toml`：构建脚本、依赖锁和 Windows MSVC 静态运行库设置。

## 构建环境（不随仓库分发）

- Windows 10/11 x64；开发与发布构建使用 MSVC 工具链，需要 Windows SDK 的 `rc.exe` 和 Rust 2024 edition 工具链。
- 项目使用 Cargo；首次构建需从 crates.io 获取锁文件中的依赖，部分音频/媒体依赖可能需要 CMake 等系统构建工具。
- 构建脚本使用 SDK 生成图标和版本资源。`dev.cmd` 是本机 Windows 开发入口，按本机路径配置，不是通用安装程序。

## 配置与使用

1. 构建时从源码编译程序；仅克隆仓库不能直接运行（仓库不提供预编译 EXE）。
2. 把构建出的 `fish-skydive.exe` 放到用于运行的空目录。
3. 首次运行使用 `defaults/settings.toml` 的模板或程序提供的设置方式；不要提交你生成的 `settings.toml` 或 `.env`。
4. 按所选服务自行配置 API 凭据；需要账号登录的功能使用程序自带的 `login` 命令。凭据和登录状态由用户本机管理。
5. 在程序目录保留需要的 `prompts/` 等运行文件；可选模型/转写服务、密钥、预算、日志和权限由用户自己配置。

实际可用功能取决于目标应用是否支持 Windows 窗口消息及系统权限；后台窗口写入依赖可回读的编辑器控件。独立虚拟光标不代替系统鼠标；未核实的操作不会作为成功结果。

## 本地构建与测试

在项目根目录、具备 Rust 和 Windows SDK 环境的 PowerShell 中：

```powershell
cargo test --locked --offline --quiet --no-fail-fast -- --test-threads=4
cargo build --locked --offline --release
```

如果本机尚未下载依赖，可去掉 `--offline` 让 Cargo 获取锁文件依赖。测试需要可写临时目录；部分真实窗口测试会创建私有的隐藏窗口或独立的演示窗口，不会操作你的个人文档。

## 隐私与发布约定

不提交 `.env`、密钥文件、个人配置、日志、`.superpowers/`、`target/`、本地备份或构建输出。发布前请自己检查 `git status` 和暂存区文件清单。

源码作者与第三方依赖的版权及许可请以相应源码/依赖声明为准；此仓库不额外声明 MIT 等开源许可。
