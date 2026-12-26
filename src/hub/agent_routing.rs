//! 可选的外部 Agent 分流：只在建卡时决定一次内部执行方式，缺省关闭。
//!
//! 配置 `{data}/runtime/config/agent-routing.json`（也兼容 `{data}/agent-routing.json`）：
//! `{"code":"dsh"}` 或 `"copilot"`。只有明确的代码改造任务才自动走外部驱动；聊天、
//! 状态查询、自动复查、业务会话推进仍走 Rumi。显式 `agent_driver` 永远优先。

use std::path::Path;

use rumi_core::protocol::AgentDriverSpec;
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RoutingConfig {
    /// 代码改造任务使用的外部驱动名；未配或空串表示不自动分流。
    code: Option<String>,
}

fn load(data: &Path) -> Option<RoutingConfig> {
    let candidates = [
        data.join("runtime/config/agent-routing.json"),
        data.join("agent-routing.json"),
    ];
    for path in candidates {
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<RoutingConfig>(&bytes) {
                Ok(config) => return Some(config),
                Err(error) => {
                    crate::log_err(data, &format!("agent-routing.json 无效，未自动分流：{error}"));
                    return None;
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                crate::log_err(data, &format!("agent-routing.json 读取失败，未自动分流：{error}"));
                return None;
            }
        }
    }
    None
}

/// 确定性代码任务信号：不是通用语义分类器，只收明确的改造/验证/提交动作或工作词汇。
fn looks_like_code_task(goal: &str) -> bool {
    let text = goal.to_ascii_lowercase();
    const SIGNALS: &[&str] = &[
        "代码", "仓库", "worktree", "git ", "commit", "提交", "合并", "pull request", "mr ",
        "单测", "单元测试", "cargo", "编译", "构建失败", "重构", "函数", "接口实现", "修 bug",
        "修复", "bug", "回归测试", "测试失败", "tui", "执行器", "runner", "hub", "架构文档",
        "实现", "部署到 test", "部署 test",
    ];
    SIGNALS.iter().any(|signal| text.contains(signal))
}

pub(super) fn route_for_new_card(
    data: &Path,
    goal: &str,
    has_code_dispatch: bool,
) -> Option<AgentDriverSpec> {
    let driver = load(data)?
        .code?
        .trim()
        .to_ascii_lowercase();
    if driver.is_empty() {
        return None;
    }
    if !matches!(driver.as_str(), "dsh" | "copilot") {
        crate::log_err(
            data,
            &format!("agent-routing.code 不支持 `{driver}`（仅 dsh/copilot），未自动分流"),
        );
        return None;
    }
    if !has_code_dispatch && !looks_like_code_task(goal) {
        return None;
    }
    Some(AgentDriverSpec {
        name: driver,
        cwd: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str, config: Option<&str>) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-agent-routing-{tag}-{}-{}",
            std::process::id(),
            rumi_core::protocol::nid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("runtime/config")).unwrap();
        if let Some(config) = config {
            std::fs::write(dir.join("runtime/config/agent-routing.json"), config).unwrap();
        }
        dir
    }

    #[test]
    fn absent_config_keeps_all_tasks_on_existing_engine() {
        let data = scratch("absent", None);
        assert!(route_for_new_card(&data, "修复 TUI 性能并跑单测", true).is_none());
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn configured_code_driver_routes_only_explicit_code_work() {
        let data = scratch("code", Some(r#"{"code":"dsh"}"#));
        let code = route_for_new_card(&data, "修复 TUI 性能，跑 cargo test 后提交", false)
            .expect("代码任务应分流");
        assert_eq!(code.name, "dsh");
        assert!(code.cwd.is_empty(), "工作目录由执行端按真实 worktree 补");
        assert!(route_for_new_card(&data, "工作区代码改造，交付 worktree:src/x.rs", false).is_some());
        assert!(route_for_new_card(&data, "帮我查一下今天 AIDE 的进展", false).is_none());
        assert!(route_for_new_card(&data, "跟进设计验收并催会话", false).is_none());
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn invalid_driver_or_config_fails_closed() {
        for config in [r#"{"code":"unknown"}"#, "{bad json"] {
            let data = scratch("invalid", Some(config));
            assert!(route_for_new_card(&data, "修复代码并测试", true).is_none());
            let _ = std::fs::remove_dir_all(data);
        }
    }
}
