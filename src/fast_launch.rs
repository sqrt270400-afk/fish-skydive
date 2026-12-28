//! Direct native Windows launcher for apps, URLs, and web searches via ShellExecuteW,
//! Registry App Paths, and cached Start Menu shortcuts — bypassing slow Start Menu UI typing.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW, RegOpenKeyExW};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, w};

const CACHE_TTL: Duration = Duration::from_secs(60);

struct ShortcutCache {
    built: Instant,
    entries: Vec<(String, PathBuf)>,
}

static SHORTCUTS: OnceLock<Mutex<Option<ShortcutCache>>> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Executable name, URI protocol (`ms-settings:`), or full path to `.exe` / `.lnk`.
    Shell(String),
    /// Direct URL opened in the default browser.
    Url(String),
    /// Specific executable launched with explicit command-line arguments (e.g. Chrome/Edge + URL).
    ShellArgs { exe: String, args: String },
}

fn normalize(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '_' | '.' | '·'))
        .collect()
}

/// Exact names only: no shortcuts, URI handlers, shell commands, or fuzzy matching.
/// Shared by the pure parallel parser, executable resolver and window selector.
pub(crate) fn direct_builtin(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "记事本" | "notepad" | "notepad.exe" => Some("notepad.exe"),
        "画图" | "paint" | "mspaint" | "mspaint.exe" => Some("mspaint.exe"),
        "计算器" | "calc" | "calculator" | "calc.exe" => Some("calc.exe"),
        "系统信息" | "系统信息工具" | "msinfo32" | "msinfo32.exe" | "system information" | "systeminformation" => {
            Some("msinfo32.exe")
        }
        "任务管理器" | "task manager" | "taskmanager" | "taskmgr" | "taskmgr.exe" => Some("taskmgr.exe"),
        _ => None,
    }
}

fn direct_builtin_path(exe: &str) -> Option<String> {
    // Prefer the registered packaged app over a forwarding launcher. A hand-off
    // to a different PID cannot safely be used to bind the worker's window.
    if matches!(exe, "notepad.exe" | "mspaint.exe")
        && let Some(path) = reg_app_path(exe)
        && Path::new(&path).is_absolute()
        && Path::new(&path).file_name().is_some_and(|name| name.eq_ignore_ascii_case(exe))
        && Path::new(&path).is_file()
    {
        return Some(path);
    }
    // Do not search the working directory or guess a shortcut for system tools.
    let mut buf = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let path = PathBuf::from(String::from_utf16(&buf[..len]).ok()?).join(exe);
    path.is_file().then(|| path.to_string_lossy().into_owned())
}

/// Other Chinese/English aliases to standard Windows executables or URI protocols.
fn builtin_candidates(raw: &str) -> &'static [&'static str] {
    match normalize(raw).as_str() {
        "chrome" | "googlechrome" | "谷歌浏览器" | "谷歌" | "浏览器" => &["chrome.exe", "msedge.exe"],
        "edge" | "microsoftedge" | "微软浏览器" | "edge浏览器" => &["msedge.exe"],
        "firefox" | "火狐" | "火狐浏览器" => &["firefox.exe"],
        "文件资源管理器" | "资源管理器" | "我的电脑" | "此电脑" | "文件夹" | "explorer" => &["explorer.exe"],
        "设置" | "系统设置" | "windows设置" | "settings" => &["ms-settings:"],
        "日历" | "calendar" => &["outlookcal:"],
        "控制面板" | "controlpanel" | "control" => &["control.exe"],
        "命令行" | "命令提示符" | "cmd" => &["cmd.exe"],
        "powershell" | "ps" => &["powershell.exe"],
        "终端" | "terminal" | "windowsterminal" | "wt" => &["wt.exe", "powershell.exe"],
        "截图" | "截图工具" | "snippingtool" => &["SnippingTool.exe", "ms-screenclip:"],
        "vscode" | "visualstudiocode" | "code" => &["Code.exe", "code.cmd"],
        "微信" | "wechat" => &["WeChat.exe", "Weixin.exe"],
        "qq" => &["QQ.exe"],
        "钉钉" | "dingtalk" => &["DingTalkLauncher.exe", "DingTalk.exe"],
        "飞书" | "feishu" | "lark" => &["Feishu.exe", "Lark.exe"],
        "word" | "winword" => &["WINWORD.EXE"],
        "excel" => &["EXCEL.EXE"],
        "ppt" | "powerpoint" => &["POWERPNT.EXE"],
        "wps" => &["ksolaunch.exe", "wps.exe"],
        "网易云音乐" | "网易云" | "cloudmusic" => &["cloudmusic.exe"],
        "qq音乐" | "qqmusic" => &["QQMusic.exe"],
        "steam" => &["steam.exe"],
        _ => &[],
    }
}

/// System built-in executables and URI schemes guaranteed to exist on Windows 10/11.
fn is_system_builtin(target: &str) -> bool {
    target.ends_with(':')
        || matches!(
            target.to_ascii_lowercase().as_str(),
            "explorer.exe" | "control.exe" | "cmd.exe" | "powershell.exe"
        )
}

fn reg_app_path(exe: &str) -> Option<String> {
    let subkey = format!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{exe}");
    let wide_sub = HSTRING::from(subkey);
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(root, &wide_sub, Some(0), KEY_READ, &mut hkey).is_ok() {
                let mut buf = [0u16; 520];
                let mut bytes = (buf.len() * 2) as u32;
                let mut ty = REG_SZ;
                let ok = RegGetValueW(
                    hkey,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    RRF_RT_REG_SZ,
                    Some(&mut ty),
                    Some(buf.as_mut_ptr().cast()),
                    Some(&mut bytes),
                )
                .is_ok();
                let _ = RegCloseKey(hkey);
                if ok && bytes >= 2 {
                    let len = ((bytes / 2) as usize).saturating_sub(1).min(buf.len());
                    let path = String::from_utf16_lossy(&buf[..len]).trim_matches('"').trim().to_string();
                    if !path.is_empty() && Path::new(&path).exists() {
                        return Some(path);
                    }
                }
            }
        }
    }
    None
}

fn find_in_path(exe: &str) -> Option<String> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn collect_shortcuts_dir(dir: &Path, depth: u8, out: &mut Vec<(String, PathBuf)>) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_shortcuts_dir(&path, depth + 1, out);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if ext.eq_ignore_ascii_case("lnk") || ext.eq_ignore_ascii_case("url") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let key = normalize(stem);
                    if !key.is_empty() && !key.contains("uninstall") && !key.contains("卸载") {
                        out.push((key, path));
                    }
                }
            }
        }
    }
}

fn scan_shortcuts() -> Vec<(String, PathBuf)> {
    let mut dirs = Vec::new();
    for (var, sub) in [
        ("ProgramData", "Microsoft\\Windows\\Start Menu\\Programs"),
        ("APPDATA", "Microsoft\\Windows\\Start Menu\\Programs"),
        ("USERPROFILE", "Desktop"),
        ("PUBLIC", "Desktop"),
    ] {
        if let Some(base) = std::env::var_os(var) {
            dirs.push(PathBuf::from(base).join(sub));
        }
    }
    let mut out = Vec::new();
    for d in dirs {
        collect_shortcuts_dir(&d, 0, &mut out);
    }
    // Prefer Start Menu entries first, deduplicate by normalized stem.
    let mut seen = HashMap::new();
    let mut deduped = Vec::with_capacity(out.len());
    for (k, p) in out {
        if seen.insert(k.clone(), ()).is_none() {
            deduped.push((k, p));
        }
    }
    deduped
}

fn find_shortcut(query: &str) -> Option<String> {
    let q = normalize(query);
    if q.chars().count() < 2 {
        return None;
    }
    let lock = SHORTCUTS.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap();
    let stale = guard.as_ref().is_none_or(|c| c.built.elapsed() > CACHE_TTL);
    if stale {
        *guard = Some(ShortcutCache { built: Instant::now(), entries: scan_shortcuts() });
    }
    let entries = &guard.as_ref().unwrap().entries;
    if let Some((_, p)) = entries.iter().find(|(k, _)| k == &q) {
        return Some(p.to_string_lossy().into_owned());
    }
    if let Some((_, p)) = entries.iter().filter(|(k, _)| k.starts_with(&q)).min_by_key(|(k, _)| k.len()) {
        return Some(p.to_string_lossy().into_owned());
    }
    entries.iter().filter(|(k, _)| k.contains(&q)).min_by_key(|(k, _)| k.len()).map(|(_, p)| p.to_string_lossy().into_owned())
}

/// Resolve an application name (Chinese or English) to a directly launchable Windows target.
pub fn resolve_app(name: &str) -> Option<Target> {
    let raw = name.trim();
    if raw.is_empty() {
        return None;
    }
    // 0. Direct URLs (`https://...` / `http://...`) launch straight in the default browser without address-bar clicking.
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Some(Target::Url(raw.into()));
    }
    // Preserve legacy spacing for standalone opens, never for parallel admission.
    if let Some(exe) = direct_builtin(raw).or_else(|| direct_builtin(&normalize(raw))) {
        return direct_builtin_path(exe).map(Target::Shell);
    }
    // 1. Known built-in aliases -> check Registry App Paths, system builtins, PATH, or shortcut match.
    let candidates = builtin_candidates(raw);
    for &exe in candidates {
        if let Some(p) = reg_app_path(exe) {
            return Some(Target::Shell(p));
        }
        if is_system_builtin(exe) {
            return Some(Target::Shell(exe.into()));
        }
        if let Some(p) = find_in_path(exe) {
            return Some(Target::Shell(p));
        }
    }
    // 2. If the user/model gave an explicit `.exe` or known name in App Paths / Start Menu shortcuts.
    let with_exe = if raw.to_ascii_lowercase().ends_with(".exe") { raw.to_string() } else { format!("{raw}.exe") };
    if raw.is_ascii() {
        if let Some(p) = reg_app_path(&with_exe) {
            return Some(Target::Shell(p));
        }
    }
    if let Some(p) = find_shortcut(raw) {
        return Some(Target::Shell(p));
    }
    for &exe in candidates {
        let stem = exe.trim_end_matches(".exe").trim_end_matches(".EXE");
        if let Some(p) = find_shortcut(stem) {
            return Some(Target::Shell(p));
        }
    }
    None
}

/// Percent-encode a query string for URL search.
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else if *b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn strip_polite(words: &str) -> &str {
    let line = words.trim().trim_end_matches(['。', '！', '!', '.', '？', '?']).trim();
    line.strip_prefix("请帮我")
        .or_else(|| line.strip_prefix("麻烦帮我"))
        .or_else(|| line.strip_prefix("帮我"))
        .or_else(|| line.strip_prefix("请"))
        .unwrap_or(line)
        .trim()
}

/// Resolve a named Chinese/English website or bare domain to an https URL.
pub fn resolve_site_url(raw: &str) -> Option<String> {
    let site = raw.trim().trim_matches(['"', '\'', '“', '”', '《', '》']);
    if site.is_empty() || site.contains(char::is_whitespace) {
        return None;
    }
    if site.starts_with("http://") || site.starts_with("https://") {
        return Some(site.into());
    }
    let named = match normalize(site).as_str() {
        "百度" | "baidu" => Some("https://www.baidu.com"),
        "b站" | "bilibili" | "哔哩哔哩" => Some("https://www.bilibili.com"),
        "知乎" | "zhihu" => Some("https://www.zhihu.com"),
        "github" => Some("https://github.com"),
        "淘宝" | "taobao" => Some("https://www.taobao.com"),
        "京东" | "jd" => Some("https://www.jd.com"),
        "抖音" | "douyin" => Some("https://www.douyin.com"),
        "小红书" => Some("https://www.xiaohongshu.com"),
        "微博" | "weibo" => Some("https://weibo.com"),
        "豆瓣" | "douban" => Some("https://www.douban.com"),
        "youtube" | "油管" => Some("https://www.youtube.com"),
        "必应" | "bing" => Some("https://www.bing.com"),
        "谷歌" | "google" => Some("https://www.google.com"),
        "deepseek" => Some("https://chat.deepseek.com"),
        "chatgpt" => Some("https://chatgpt.com"),
        "腾讯视频" => Some("https://v.qq.com"),
        "爱奇艺" => Some("https://www.iqiyi.com"),
        _ => None,
    };
    if let Some(u) = named {
        return Some(u.into());
    }
    // Bare domain like `github.com`, `www.baidu.com`, `docs.rs/tokio`.
    if site.is_ascii() && site.contains('.') && !site.starts_with('.') && !site.ends_with('.') {
        let host = site.split('/').next().unwrap_or("");
        let tld = host.rsplit('.').next().unwrap_or("");
        if matches!(tld.to_ascii_lowercase().as_str(), "com" | "cn" | "org" | "net" | "io" | "dev" | "ai" | "gov" | "edu" | "app" | "me" | "co" | "tv" | "rs" | "gg") {
            return Some(format!("https://{site}"));
        }
    }
    None
}

fn browser_target(browser: Option<&str>, url: String) -> Target {
    if let Some(b) = browser {
        if !matches!(normalize(b).as_str(), "浏览器" | "网页") {
            if let Some(Target::Shell(exe)) = resolve_app(b) {
                return Target::ShellArgs { exe, args: url };
            }
        }
    }
    Target::Url(url)
}

fn strip_connector(s: &str) -> &str {
    let mut cur = s.trim_start_matches(['，', ',', '、', ' ']).trim();
    for conn in ["并且", "然后", "接着", "再去", "并", "再", "去"] {
        if let Some(rest) = cur.strip_prefix(conn) {
            cur = rest.trim();
            break;
        }
    }
    cur
}

/// Resolve standalone direct web URLs, instant web searches, and compound
/// "打开[浏览器]搜索/访问 <query/site>" requests (0 LLM calls).
pub fn resolve_quick_url(words: &str) -> Option<(String, Target)> {
    let line = words.trim().trim_end_matches(['。', '！', '!', '.', '？', '?']).trim();
    if line.is_empty() || line.contains('\n') {
        return None;
    }
    let body = strip_polite(line);

    // 0. Direct bare URL pasted or typed by the user.
    if body.starts_with("http://") || body.starts_with("https://") {
        if let Some(url) = resolve_site_url(body) {
            return Some((format!("打开 {body}"), Target::Url(url)));
        }
    }

    // 1. Compound browser + search/visit: "打开谷歌浏览器搜索 xxx", "用Chrome访问 github.com", "打开Edge并打开知乎"
    let browser_head = body
        .strip_prefix("打开")
        .or_else(|| body.strip_prefix("启动"))
        .or_else(|| body.strip_prefix("用"))
        .or_else(|| body.strip_prefix("使用"));
    if let Some(after_verb) = browser_head.map(str::trim) {
        const BROWSERS: &[&str] = &[
            "谷歌浏览器", "google chrome", "googlechrome", "chrome浏览器", "chrome",
            "edge浏览器", "microsoft edge", "微软浏览器", "edge",
            "火狐浏览器", "firefox", "火狐", "浏览器",
        ];
        let lower = after_verb.to_lowercase();
        for &b in BROWSERS {
            if lower.starts_with(b) && after_verb.len() > b.len() {
                let tail = strip_connector(&after_verb[b.len()..]);
                for (kw, base) in [
                    ("百度搜索", "https://www.baidu.com/s?wd="),
                    ("百度一下", "https://www.baidu.com/s?wd="),
                    ("谷歌搜索", "https://www.google.com/search?q="),
                    ("必应搜索", "https://www.bing.com/search?q="),
                    ("搜索一下", "https://www.baidu.com/s?wd="),
                    ("搜索", "https://www.baidu.com/s?wd="),
                    ("搜一下", "https://www.baidu.com/s?wd="),
                    ("搜", "https://www.baidu.com/s?wd="),
                    ("查一下", "https://www.baidu.com/s?wd="),
                    ("查询", "https://www.baidu.com/s?wd="),
                ] {
                    if let Some(q) = tail.strip_prefix(kw).map(str::trim).filter(|q| !q.is_empty()) {
                        let url = format!("{base}{}", url_encode(q));
                        return Some((format!("浏览器搜索 {q}"), browser_target(Some(b), url)));
                    }
                }
                for kw in ["打开", "访问", "进入", "去"] {
                    if let Some(site) = tail.strip_prefix(kw).map(str::trim).filter(|s| !s.is_empty()) {
                        if let Some(url) = resolve_site_url(site) {
                            return Some((format!("打开 {site}"), browser_target(Some(b), url)));
                        }
                    }
                }
                if let Some(url) = resolve_site_url(tail) {
                    return Some((format!("打开 {tail}"), browser_target(Some(b), url)));
                }
                break;
            }
        }
    }

    // 2. Direct search phrases: "百度搜索 X", "谷歌搜索 X", "搜索 X", "查一下 X"
    for (prefix, base, label, check_local) in [
        ("百度搜索", "https://www.baidu.com/s?wd=", "百度搜索", false),
        ("百度一下", "https://www.baidu.com/s?wd=", "百度搜索", false),
        ("谷歌搜索", "https://www.google.com/search?q=", "谷歌搜索", false),
        ("google搜索", "https://www.google.com/search?q=", "谷歌搜索", false),
        ("必应搜索", "https://www.bing.com/search?q=", "必应搜索", false),
        ("必应搜", "https://www.bing.com/search?q=", "必应搜索", false),
        ("bing搜索", "https://www.bing.com/search?q=", "必应搜索", false),
        ("上网搜索", "https://www.baidu.com/s?wd=", "搜索", false),
        ("上网搜", "https://www.baidu.com/s?wd=", "搜索", false),
        ("网上搜索", "https://www.baidu.com/s?wd=", "搜索", false),
        ("搜一下", "https://www.baidu.com/s?wd=", "搜索", true),
        ("搜索一下", "https://www.baidu.com/s?wd=", "搜索", true),
        ("搜索", "https://www.baidu.com/s?wd=", "搜索", true),
        ("查一下", "https://www.baidu.com/s?wd=", "搜索", true),
    ] {
        if let Some(q) = body.strip_prefix(prefix).map(str::trim).filter(|q| !q.is_empty()) {
            // Do not hijack local screen/file/window search requests when no web engine was named.
            if check_local
                && ["当前", "屏幕", "画面", "页面", "这里", "这个", "文件", "电脑", "本地", "刚才", "设置", "聊天"]
                    .iter()
                    .any(|w| q.contains(w))
            {
                return None;
            }
            return Some((format!("{label} {q}"), Target::Url(format!("{base}{}", url_encode(q)))));
        }
    }

    // 3. Direct site/URL open: "打开百度", "访问 github.com"
    let site = body.strip_prefix("打开").or_else(|| body.strip_prefix("访问")).map(str::trim)?;
    let url = resolve_site_url(site)?;
    Some((format!("打开 {site}"), Target::Url(url)))
}

/// Shared safeguards for the worker parser and the older foreground app/site shortcut.
fn multi_open_body(words: &str) -> Option<&str> {
    let line = words.trim().trim_end_matches(['。', '！', '!', '.']).trim();
    if words.contains(char::is_control) || line.ends_with(['?', '？']) || line.contains('|') {
        return None;
    }
    Some(strip_polite(line))
}

fn app_list(rest: &str) -> String {
    rest.replace("以及", "和").replace("还有", "和").replace(['与', '、', '，', ','], "和")
}

/// Parse a complete open-only instruction into 2–8 plain `new:` app names.
/// No resolution, registry/shortcut lookup, or launching during recognition.
pub fn parallel_apps(words: &str) -> Option<Vec<String>> {
    fn strip_one<'a>(s: &'a str, prefixes: &[&str]) -> Option<&'a str> {
        prefixes.iter().find_map(|p| s.strip_prefix(p)).map(str::trim_start)
    }

    let body = multi_open_body(words)?;
    let background = ["在后台", "后台"];
    let together = ["同时", "一起", "并行", "并发"];
    let command = if let Some(rest) = strip_one(body, &background) {
        strip_one(rest, &together).unwrap_or(rest)
    } else if let Some(rest) = strip_one(body, &together) {
        strip_one(rest, &background).unwrap_or(rest)
    } else {
        body
    };
    let list = app_list(strip_one(command, &["打开", "启动"])?);
    let mut apps = Vec::new();
    // Don't guess whether “两个记事本和画图” means two or three windows.
    let counted = list.contains('个');
    for part in list.split('和').map(str::trim) {
        let (count, name) = if counted {
            let (n, name) = part.split_once('个')?;
            let count = match n.trim() {
                "1" | "一" => 1,
                "2" | "两" | "二" => 2,
                "3" | "三" => 3,
                "4" | "四" => 4,
                "5" | "五" => 5,
                "6" | "六" => 6,
                "7" | "七" => 7,
                "8" | "八" => 8,
                _ => return None,
            };
            (count, name)
        } else {
            (1, part)
        };
        if apps.len() + count > 8 {
            return None;
        }
        let name = name.strip_suffix("窗口").unwrap_or(name).trim();
        direct_builtin(name)?;
        apps.extend(std::iter::repeat_n(name.to_owned(), count));
    }
    (apps.len() >= 2).then_some(apps)
}

/// Resolve parallel multi-app / multi-site open commands like "同时打开记事本和计算器" (0 LLM calls).
pub fn resolve_multi_open(words: &str) -> Option<Vec<(String, Target)>> {
    let body = multi_open_body(words)?;
    let rest = body
        .strip_prefix("同时打开")
        .or_else(|| body.strip_prefix("同时启动"))
        .or_else(|| body.strip_prefix("一起打开"))
        .or_else(|| body.strip_prefix("并行打开"))
        .or_else(|| body.strip_prefix("打开"))
        .or_else(|| body.strip_prefix("启动"))?
        .trim();
    if rest.is_empty() {
        return None;
    }
    const FORBID: &[&str] = &["然后", "接着", "输入", "写", "搜索", "查找", "点", "删", "关", "发"];
    if FORBID.iter().any(|w| rest.contains(w)) {
        return None;
    }
    let normalized = app_list(rest);
    let parts: Vec<&str> = normalized.split('和').map(str::trim).collect();
    if !(2..=6).contains(&parts.len()) || parts.contains(&"") {
        return None;
    }
    let mut resolved = Vec::with_capacity(parts.len());
    for p in parts {
        if let Some(url) = resolve_site_url(p) {
            resolved.push((p.to_string(), Target::Url(url)));
        } else if direct_builtin(p).is_none() && direct_builtin(&normalize(p)).is_some() {
            return None; // Don't launch a misspelled built-in rejected by parallel_apps.
        } else if let Some(target) = resolve_app(p) {
            resolved.push((p.to_string(), target));
        } else {
            return None;
        }
    }
    Some(resolved)
}

/// Resolve literal "打开<程序>[并/然后][输入/写]<文本>" compound commands (0 LLM calls).
/// Deliberately rejects generative prompts ("写一首诗", "写一篇总结") so those go to the LLM.
pub fn resolve_open_and_type(words: &str) -> Option<(String, String)> {
    let line = words.trim().trim_end_matches(['。', '！', '!', '.']).trim();
    if line.is_empty() || line.contains('\n') {
        return None;
    }
    let body = strip_polite(line);
    let rest = body.strip_prefix("打开").or_else(|| body.strip_prefix("启动"))?.trim();
    const APPS: &[&str] = &["记事本", "notepad"];
    let lower = rest.to_lowercase();
    let app = APPS.iter().copied().find(|a| lower.starts_with(a))?;
    let tail = strip_connector(&rest[app.len()..]);
    let text = tail
        .strip_prefix("输入")
        .or_else(|| tail.strip_prefix("打字"))
        .or_else(|| tail.strip_prefix("写入"))
        .or_else(|| tail.strip_prefix("写上"))
        .or_else(|| tail.strip_prefix("写"))?
        .trim()
        .trim_start_matches(['：', ':'])
        .trim()
        .trim_matches(['"', '\'', '“', '”']);
    if text.is_empty() || text.chars().count() > 500 {
        return None;
    }
    const GENERATIVE: &[&str] = &["一首", "一篇", "一段", "一个", "一份", "关于", "帮我", "给我", "几句", "总结", "报告", "代码"];
    if GENERATIVE.iter().any(|g| text.starts_with(g)) {
        return None;
    }
    resolve_app(app)?;
    Some((app.to_string(), text.to_string()))
}

/// Resolve unambiguous standalone single-hotkey desktop commands (0 LLM calls).
pub fn resolve_quick_hotkey(words: &str) -> Option<(&'static str, &'static str)> {
    let body = strip_polite(words);
    match body {
        "显示桌面" | "返回桌面" | "回到桌面" => Some(("显示桌面", "win+d")),
        "最小化当前窗口" | "最小化窗口" => Some(("最小化窗口", "win+down")),
        "最大化当前窗口" | "最大化窗口" => Some(("最大化窗口", "win+up")),
        "切换窗口" => Some(("切换窗口", "alt+tab")),
        "任务视图" | "打开任务视图" => Some(("任务视图", "win+tab")),
        "新建标签页" => Some(("新建标签页", "ctrl+t")),
        "关闭标签页" | "关闭当前标签页" => Some(("关闭标签页", "ctrl+w")),
        "恢复标签页" | "重新打开标签页" => Some(("恢复标签页", "ctrl+shift+t")),
        "刷新页面" | "刷新" => Some(("刷新", "f5")),
        "全选" => Some(("全选", "ctrl+a")),
        "复制" => Some(("复制", "ctrl+c")),
        "粘贴" => Some(("粘贴", "ctrl+v")),
        "撤销" => Some(("撤销", "ctrl+z")),
        "保存" => Some(("保存", "ctrl+s")),
        "静音" | "取消静音" => Some(("静音切换", "volume_mute")),
        "调高音量" | "增大音量" | "声音大一点" | "音量大一点" => Some(("调高音量", "volume_up")),
        "调低音量" | "减小音量" | "声音小一点" | "音量小一点" => Some(("调低音量", "volume_down")),
        _ => None,
    }
}

/// Extract a standalone app name from a simple "打开 X" / "启动 X" phrase (rejecting compound multi-step tasks).
pub fn parse_standalone_open(words: &str) -> Option<String> {
    let line = words.trim().trim_end_matches(['。', '！', '!', '.']).trim();
    if line.is_empty() || line.contains(['\n', '，', ',', '；', ';']) {
        return None;
    }
    let body = line
        .strip_prefix("请帮我")
        .or_else(|| line.strip_prefix("帮我"))
        .or_else(|| line.strip_prefix('请'))
        .unwrap_or(line)
        .trim();
    let name = body.strip_prefix("打开").or_else(|| body.strip_prefix("启动"))?.trim();
    if name.is_empty() || name.chars().count() > 24 {
        return None;
    }
    // Reject compound instructions that need additional steps after opening.
    const COMPOUND: &[&str] = &["然后", "接着", "并且", "并", "再", "输入", "写", "搜索", "查找", "点", "里", "中", "把", "帮"];
    if COMPOUND.iter().any(|w| name.contains(w)) {
        return None;
    }
    Some(name.into())
}

/// Execute a resolved target directly through Windows Shell (`ShellExecuteW`).
pub fn execute(target: &Target) -> bool {
    let res = match target {
        Target::Shell(s) | Target::Url(s) => {
            let wide = HSTRING::from(s.as_str());
            unsafe { ShellExecuteW(None, w!("open"), &wide, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) }
        }
        Target::ShellArgs { exe, args } => {
            let w_exe = HSTRING::from(exe.as_str());
            let w_args = HSTRING::from(args.as_str());
            unsafe { ShellExecuteW(None, w!("open"), &w_exe, &w_args, PCWSTR::null(), SW_SHOWNORMAL) }
        }
    };
    (res.0 as isize) > 32
}

/// Launch multiple targets concurrently across OS threads; returns the number launched.
pub fn execute_parallel(targets: &[(String, Target)]) -> usize {
    std::thread::scope(|s| {
        let handles: Vec<_> = targets.iter().map(|(_, t)| s.spawn(move || execute(t))).collect();
        handles.into_iter().filter_map(|h| h.join().ok().filter(|&ok| ok)).count()
    })
}

/// Directly launch an app by name if resolvable; returns `true` when Windows accepted the launch.
pub fn launch_app(name: &str) -> bool {
    let Some(target) = resolve_app(name) else { return false };
    execute(&target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_builtin_names_resolve_to_the_expected_executable() {
        for (name, expected) in [
            ("msinfo32", "msinfo32.exe"),
            ("MSINFO32.EXE", "msinfo32.exe"),
            ("系统信息", "msinfo32.exe"),
            ("System Information", "msinfo32.exe"),
            ("notepad.exe", "notepad.exe"),
            ("MSPaint.exe", "mspaint.exe"),
            ("calc.exe", "calc.exe"),
            ("taskmgr.exe", "taskmgr.exe"),
        ] {
            let target = resolve_app(name);
            assert!(
                matches!(&target, Some(Target::Shell(path)) if Path::new(path).is_absolute()
                    && Path::new(path).file_name().is_some_and(|exe| exe.eq_ignore_ascii_case(expected))),
                "{name}: {target:?}"
            );
        }
    }

    #[test]
    fn parallel_apps_preserves_each_requested_builtin_in_order() {
        assert_eq!(parallel_apps("后台同时打开记事本和系统信息").unwrap(), ["记事本", "系统信息"]);
        assert_eq!(parallel_apps("打开记事本和画图").unwrap(), ["记事本", "画图"]);
        assert_eq!(parallel_apps("后台并发打开画图与任务管理器").unwrap(), ["画图", "任务管理器"]);
        assert_eq!(
            parallel_apps("请帮我在后台并行启动 Notepad.exe、MSINFO32.EXE 以及计算器。").unwrap(),
            ["Notepad.exe", "MSINFO32.EXE", "计算器"]
        );
    }

    #[test]
    fn parallel_apps_expands_only_bounded_window_counts() {
        assert_eq!(parallel_apps("同时打开三个记事本窗口").unwrap(), ["记事本"; 3]);
        assert_eq!(parallel_apps("同时在后台打开两个记事本").unwrap(), ["记事本"; 2]);
        assert_eq!(parallel_apps("打开 8 个 Notepad 窗口").unwrap(), ["Notepad"; 8]);
        assert_eq!(parallel_apps("打开一个记事本和一个画图").unwrap(), ["记事本", "画图"]);
        for bad in [
            "打开记事本", "打开一个记事本窗口", "打开9个记事本", "打开十二个画图窗口",
            "打开两个记事本和画图", "打开五个记事本和四个画图",
            "打开记事本、画图、记事本、画图、记事本、画图、记事本、画图、记事本",
        ] {
            assert!(parallel_apps(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn parallel_apps_rejects_ambiguous_or_non_launch_requests_in_full() {
        for bad in [
            "记事本和画图", "不要打开记事本和画图", "打开记事本或画图", "先打开记事本和画图",
            "打开记事本然后打开画图", "打开记事本和画图再输入文字", "打开记事本和画图并保存",
            "打开记事本和系统信息，写一段总结", "打开记事本和画图？", "打开记事本和\n画图",
            "打开记事本和https://example.com", "打开记事本和百度", "打开记事本和设置",
            "打开记事本和unknown.exe", "打开记事本和cmd.exe", "打开记事本和msinfo32 /report out.txt",
            r"打开记事本和C:\tmp\notepad.exe", "打开记事本和note.pad", "打开记事本|画图",
            "打开记事本、、画图", "打开记事本和画图和", "打开记事本和画图和未知程序",
        ] {
            assert!(parallel_apps(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn malformed_app_lists_do_not_fall_through_to_foreground_multi_open() {
        for bad in ["打开记事本和画图？", "打开记事本|画图", "打开记事本、、画图", "打开记事本和画图和", "打开记事本和note.pad"] {
            assert!(resolve_multi_open(bad).is_none(), "{bad}");
        }
        let mixed = resolve_multi_open("打开记事本和https://example.com/?q=1").unwrap();
        assert_eq!(mixed[1].1, Target::Url("https://example.com/?q=1".into()));
    }

    #[test]
    fn resolves_builtin_apps_and_rejects_compound_open_requests() {
        assert_eq!(parse_standalone_open("帮我打开记事本。").as_deref(), Some("记事本"));
        assert_eq!(parse_standalone_open("打开谷歌浏览器").as_deref(), Some("谷歌浏览器"));
        assert_eq!(parse_standalone_open("打开 Chrome").as_deref(), Some("Chrome"));
        assert!(parse_standalone_open("打开记事本然后输入文字").is_none());
        assert!(parse_standalone_open("打开浏览器搜索天气").is_none());
        assert!(parse_standalone_open("打开记事本，写你好").is_none());

        assert!(resolve_app("记事本").is_some());
        assert!(resolve_app("计算器").is_some());
        assert!(resolve_app("画图").is_some());
        assert!(resolve_app("设置").is_some());
        assert!(resolve_app("文件资源管理器").is_some());
        assert!(resolve_app("不存在的虚构应用xyz123").is_none());
    }

    #[test]
    fn resolves_quick_urls_searches_and_hotkeys() {
        assert_eq!(
            resolve_app("https://www.bing.com/search?q=test"),
            Some(Target::Url("https://www.bing.com/search?q=test".into()))
        );
        assert_eq!(
            resolve_quick_url("https://github.com").unwrap().1,
            Target::Url("https://github.com".into())
        );
        assert_eq!(
            resolve_quick_url("打开百度").unwrap().1,
            Target::Url("https://www.baidu.com".into())
        );
        assert_eq!(
            resolve_quick_url("帮我百度搜索 rust 性能优化").unwrap().1,
            Target::Url("https://www.baidu.com/s?wd=rust+%E6%80%A7%E8%83%BD%E4%BC%98%E5%8C%96".into())
        );
        assert_eq!(resolve_quick_hotkey("显示桌面"), Some(("显示桌面", "win+d")));
        assert!(resolve_quick_hotkey("显示桌面然后打开记事本").is_none());
        // Compound browser + search/visit
        assert!(matches!(
            resolve_quick_url("打开谷歌浏览器搜索明天天气"),
            Some((_, Target::ShellArgs { args, .. } | Target::Url(args))) if args.contains("baidu.com/s?wd=")
        ));
        assert!(matches!(
            resolve_quick_url("用Edge访问 github.com"),
            Some((_, Target::ShellArgs { args, .. } | Target::Url(args))) if args == "https://github.com"
        ));
        assert!(resolve_quick_url("搜索当前页面里的价格").is_none());
        // Parallel multi-open
        let multi = resolve_multi_open("同时打开记事本和计算器").unwrap();
        assert_eq!(multi.len(), 2);
        assert!(resolve_multi_open("打开记事本并写你好").is_none());
        // Compound open + type
        assert_eq!(
            resolve_open_and_type("打开记事本并输入 Hello World"),
            Some(("记事本".into(), "Hello World".into()))
        );
        assert!(resolve_open_and_type("打开记事本写一首关于春天的诗").is_none());
    }
}
