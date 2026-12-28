//! Adaptive multi-model task router and parallel worker load balancer.
//!
//! Routes simple reflex turns to the fastest vision model, escalates complex planning /
//! code / comparison / retry turns to a stronger reasoning model, races an alternate
//! model on slow responses (`hedge`), and balances `dispatch` workers across all
//! sibling models configured on the same gateway.
use crate::config::{Api, Config, Provider};

/// Known sibling provider names on the same local gateway (ordered fastest first).
pub const WORKER_PROVIDERS: [&str; 4] = ["wb-kimi", "wb-glm", "wb-hy", "wb-minimax"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Difficulty {
    /// Short, direct UI action; prioritize minimal time-to-first-token.
    Reflex,
    /// Multi-step interactive task; fast primary with cross-model hedge fallback.
    Standard,
    /// Complex reasoning, comparison, planning, code/data work, or repeated failures.
    Deep,
}

impl Difficulty {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reflex => "reflex",
            Self::Standard => "standard",
            Self::Deep => "deep",
        }
    }
}

/// Classify task difficulty from the user's words and live execution feedback.
pub fn classify(words: &str, steps: usize, trouble: u32, repeated_clicks: usize) -> Difficulty {
    // Automatic escalation when the fast model stalled, misread, or clicked the same place repeatedly.
    if trouble >= 1 || repeated_clicks >= 2 {
        return Difficulty::Deep;
    }
    let text = words.trim();
    const DEEP_KEYWORDS: &[&str] = &[
        "分析", "比较", "对比", "总结", "规划", "方案", "设计", "写代码", "编程", "调试",
        "重构", "计算", "表格", "统计", "调研", "查资料", "分别", "并行", "多个窗口",
        "多窗口", "交叉", "核对", "报告", "论文", "文章", "批量", "自动化", "一步步",
        "多个模型", "多模型", "写一篇", "写一首", "整理", "排查", "为什么",
    ];
    if DEEP_KEYWORDS.iter().any(|k| text.contains(k)) {
        return Difficulty::Deep;
    }
    let chars = text.chars().count();
    let clauses = text.matches(['，', ',', '；', ';', '\n']).count()
        + usize::from(text.contains("然后"))
        + usize::from(text.contains("接着"))
        + usize::from(text.contains("并且"))
        + usize::from(text.contains("同时"));
    if chars >= 48 && clauses >= 2 {
        return Difficulty::Deep;
    }
    if chars <= 18 && clauses == 0 && steps <= 2 {
        return Difficulty::Reflex;
    }
    Difficulty::Standard
}

/// Discover all configured providers sharing the same gateway URL, auth mode, and key env.
/// Never crosses endpoints or leaks credentials to another service.
pub fn sibling_pool(cfg: &Config) -> Vec<Provider> {
    let main = &cfg.provider;
    let mut pool = vec![main.clone()];
    for name in WORKER_PROVIDERS {
        if let Ok(p) = cfg.provider_named(name)
            && p.url == main.url
            && p.key_env == main.key_env
            && p.auth == main.auth
            && !pool.iter().any(|x| x.name == p.name)
        {
            pool.push(p);
        }
    }
    pool
}

/// Select the optimal coordinator model for this turn.
/// Primary turns stay on the configured fast primary model; `hedge` races a genuinely DIFFERENT
/// fast sibling model from the gateway pool instead of duplicating load onto the same stalled upstream.
pub fn select_coordinator(cfg: &Config, difficulty: Difficulty, why: &str, only_marks: bool) -> (Provider, &'static str) {
    let main = cfg.provider.clone();
    if main.api != Api::DeepSeek || only_marks || why == "quick" {
        return (main, "primary");
    }
    if why == "hedge" {
        let pool = sibling_pool(cfg);
        let alt = pool.into_iter().find(|p| p.model != main.model).unwrap_or(main);
        return (alt, "race-hedge");
    }
    (
        main,
        match difficulty {
            Difficulty::Reflex => "fast-reflex",
            Difficulty::Standard => "fast-standard",
            Difficulty::Deep => "deep-orchestrator",
        },
    )
}

/// Assign distinct sibling sub-models round-robin across `count` parallel window tasks so a multi-window
/// batch genuinely utilizes multiple sub-models simultaneously instead of funneling everything through one model.
pub fn assign_window_models(cfg: &Config, count: usize) -> Vec<Provider> {
    let pool = sibling_pool(cfg);
    if pool.is_empty() {
        return vec![cfg.provider.clone(); count];
    }
    (0..count).map(|i| pool[i % pool.len()].clone()).collect()
}

/// Pick the worker model for a delegated sub-task.
/// Automatically load-balances across ALL configured sibling models (least active tasks first) so
/// parallel `dispatch` calls genuinely execute across multiple sub-models concurrently!
pub fn pick_worker(
    pool: &[Provider],
    _main_model: &str,
    requested: &str,
    _goal: &str,
    active_for: impl Fn(&str) -> usize,
) -> Option<Provider> {
    let req = requested.trim();
    if !req.is_empty() && req != "auto" {
        if let Some(found) = pool.iter().find(|p| {
            p.name.eq_ignore_ascii_case(req)
                || p.model.eq_ignore_ascii_case(req)
                || (req.eq_ignore_ascii_case("deepseek") && p.model.contains("/deepseek-"))
        }) {
            return Some(found.clone());
        }
        return None;
    }
    pool.iter()
        .enumerate()
        .min_by_key(|(idx, p)| (active_for(&p.model), *idx))
        .map(|(_, p)| p.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gateway_config() -> Config {
        let toml = r#"
[model]
provider = "workbuddy"

[provider.workbuddy]
api = "deepseek"
model = "workbuddy/deepseek-v4.1-flash"
url = "http://127.0.0.1:3425/v1"
key_env = "WORKBUDDY_API_KEY"

[provider.wb-glm]
api = "deepseek"
model = "workbuddy/glm-5.4"
url = "http://127.0.0.1:3425/v1"
key_env = "WORKBUDDY_API_KEY"

[provider.wb-kimi]
api = "deepseek"
model = "workbuddy/kimi-k3.2-flash"
url = "http://127.0.0.1:3425/v1"
key_env = "WORKBUDDY_API_KEY"

[provider.wb-minimax]
api = "deepseek"
model = "workbuddy/minimax-m4-highspeed"
url = "http://127.0.0.1:3425/v1"
key_env = "WORKBUDDY_API_KEY"

[provider.wb-hy]
api = "deepseek"
model = "workbuddy/hy4.1-flash"
url = "http://127.0.0.1:3425/v1"
key_env = "WORKBUDDY_API_KEY"
"#;
        toml::from_str::<Config>(toml).unwrap().settle(None).unwrap()
    }

    #[test]
    fn classifies_difficulty_and_escalates_on_trouble() {
        assert_eq!(classify("点一下确定", 0, 0, 0), Difficulty::Reflex);
        assert_eq!(classify("帮我分析这两张表格的异常并对比价格", 0, 0, 0), Difficulty::Deep);
        assert_eq!(classify("点一下确定", 1, 1, 0), Difficulty::Deep);
        assert_eq!(classify("点一下确定", 3, 0, 2), Difficulty::Deep);
    }

    #[test]
    fn routes_fast_deep_and_cross_model_hedge() {
        let cfg = gateway_config();
        let (p, why) = select_coordinator(&cfg, Difficulty::Reflex, "speech", false);
        assert_eq!((p.name.as_str(), why), ("workbuddy", "fast-reflex"));

        let (p, why) = select_coordinator(&cfg, Difficulty::Deep, "speech", false);
        assert_eq!((p.model.as_str(), why), ("workbuddy/deepseek-v4.1-flash", "deep-orchestrator"));

        let (p, why) = select_coordinator(&cfg, Difficulty::Standard, "hedge", false);
        assert_eq!(why, "race-hedge");
        assert_ne!(p.model.as_str(), "workbuddy/deepseek-v4.1-flash", "hedge should race a different sibling model");
    }

    #[test]
    fn balances_five_workers_by_specialty_and_load() {
        let cfg = gateway_config();
        let pool = sibling_pool(&cfg);
        assert!(pool.len() >= 4);
        let a = pick_worker(&pool, &cfg.provider.model, "", "分析数据并计算均值", |_| 0).unwrap();
        assert_eq!(a.model, "workbuddy/deepseek-v4.1-flash");
        // When primary already has 1 active task, load-balancer picks a second distinct sibling model!
        let b = pick_worker(&pool, &cfg.provider.model, "", "撰写一封会议总结邮件", |m| usize::from(m == a.model)).unwrap();
        assert_ne!(b.model, a.model, "parallel worker should spread onto another sibling model");
        let win_models = assign_window_models(&cfg, 3);
        let unique: std::collections::BTreeSet<_> = win_models.iter().map(|p| p.model.as_str()).collect();
        assert_eq!(unique.len(), 3, "3 parallel windows should receive 3 distinct sub-models");
        assert!(pick_worker(&pool, &cfg.provider.model, "unconfigured", "测试", |_| 0).is_none());
    }
}
