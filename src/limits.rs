//! 执行位上限的唯一解析处：hub 调度、池视图、客户端本地队列共用这一份。
//! 可选 `{data}/execution-nodes.json`：`{"default":8,"nodes":{"owner/device":2},"cron":1,"session":8}`。
//! 生效值按「本机节点名 > default > BACKGROUND_SLOTS」取；0 或非法配置返回错误，不派发。
//! 对话 lane 不单列配额：缺省跟任务 lane 同容量（`session` 只在要单独收紧时写）。
//! 配置文件只在这里读：别的模块别再自己解析一遍。

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

/// 配置文件名。
pub(crate) const CONFIG_FILE: &str = "execution-nodes.json";

/// cron 卡专用槽位的缺省值：固定 1，保证任务线永远有空槽。
pub(crate) const CRON_SLOTS: usize = 1;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct NodeLimits {
    default: Option<usize>,
    nodes: HashMap<String, usize>,
    cron: Option<usize>,
    session: Option<usize>,
}

impl NodeLimits {
    /// 缺文件当没配；读到但解析不了、或默认值/节点值写了 0，都算配置错。
    pub(crate) fn load(data: &Path) -> Result<Self, String> {
        let bytes = match std::fs::read(data.join(CONFIG_FILE)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(format!("节点执行位配置无法读取：{error}")),
        };
        let limits: Self = serde_json::from_slice(&bytes)
            .map_err(|error| format!("节点执行位配置无效：{error}"))?;
        if limits.default == Some(0)
            || limits.cron == Some(0)
            || limits.session == Some(0)
            || limits.nodes.values().any(|limit| *limit == 0)
        {
            return Err("节点执行位配置必须大于零".into());
        }
        Ok(limits)
    }

    /// 本机节点名命中就用它，其次 default，都没有才是常量缺省。
    pub(crate) fn background(&self, node: &str) -> usize {
        self.nodes
            .get(node)
            .copied()
            .or(self.default)
            .unwrap_or(rumi_core::protocol::BACKGROUND_SLOTS)
    }

    pub(crate) fn cron(&self) -> usize {
        self.cron.unwrap_or(CRON_SLOTS)
    }

    /// 对话 lane 容量：没写 `session` 就跟任务 lane 同容量，不再固定一条。
    pub(crate) fn session(&self, node: &str) -> usize {
        self.session.unwrap_or_else(|| self.background(node))
    }

    pub(crate) fn nodes(&self) -> &HashMap<String, usize> {
        &self.nodes
    }
}

/// hub 侧现读现用：派发门禁要立刻反映配置，配错就报错不派发。
pub(crate) fn background_limit(data: &Path, node: &str) -> Result<usize, String> {
    Ok(NodeLimits::load(data)?.background(node))
}

/// 对话 lane 的现读现用入口，同样配错就报错不派发。
pub(crate) fn session_limit(data: &Path, node: &str) -> Result<usize, String> {
    Ok(NodeLimits::load(data)?.session(node))
}

/// 客户端侧快照：开机（或 `/reload` 重启 TUI）读一次盘，之后只按内存里的节点名查表。
/// 改了 execution-nodes.json 要 /reload 才生效，别按帧读文件。
pub(crate) struct LocalLimits {
    device: String,
    limits: Result<NodeLimits, String>,
}

impl Default for LocalLimits {
    fn default() -> Self {
        Self {
            device: String::new(),
            limits: Ok(NodeLimits::default()),
        }
    }
}

impl LocalLimits {
    pub(crate) fn load(data: &Path) -> Self {
        Self {
            device: crate::client::device::stable_device(data),
            limits: NodeLimits::load(data),
        }
    }

    /// 配置坏了返回 0：本机不再起后台任务，与 hub 那边「报错不派发」一致。
    pub(crate) fn background(&self, person: &str) -> usize {
        match &self.limits {
            Ok(limits) => {
                let node = rumi_core::protocol::device_agent_target(person, &self.device, "");
                limits.background(&node)
            }
            Err(_) => 0,
        }
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.limits.as_ref().err().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, text: &str) {
        std::fs::write(dir.join(CONFIG_FILE), text).unwrap();
    }

    #[test]
    fn missing_config_uses_the_amplified_default() {
        let dir = crate::test_util::scratch();
        assert_eq!(
            background_limit(&dir, "alice/mbp").unwrap(),
            rumi_core::protocol::BACKGROUND_SLOTS
        );
        assert_eq!(background_limit(&dir, "alice/mbp").unwrap(), 8);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn node_entry_wins_over_default_and_default_wins_over_the_constant() {
        let dir = crate::test_util::scratch();
        write(&dir, r#"{"default":8,"nodes":{"alice/mbp":2}}"#);
        assert_eq!(background_limit(&dir, "alice/mbp").unwrap(), 2);
        assert_eq!(background_limit(&dir, "bob/studio").unwrap(), 8);
        assert_eq!(NodeLimits::load(&dir).unwrap().cron(), CRON_SLOTS);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn session_lane_defaults_to_task_lane_and_can_be_tuned() {
        let dir = crate::test_util::scratch();
        assert_eq!(
            session_limit(&dir, "alice/mbp").unwrap(),
            8,
            "没配 session 就跟任务 lane 同容量"
        );
        write(&dir, r#"{"default":5,"nodes":{"alice/mbp":3}}"#);
        assert_eq!(session_limit(&dir, "alice/mbp").unwrap(), 3);
        assert_eq!(session_limit(&dir, "bob/studio").unwrap(), 5);
        write(&dir, r#"{"default":5,"session":2}"#);
        assert_eq!(session_limit(&dir, "bob/studio").unwrap(), 2);
        write(&dir, r#"{"session":0}"#);
        assert!(
            session_limit(&dir, "bob/studio").is_err(),
            "0 也算配错，不派发"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn zero_or_invalid_config_is_an_error_so_nothing_is_dispatched() {
        let dir = crate::test_util::scratch();
        write(&dir, r#"{"default":0}"#);
        let error = background_limit(&dir, "alice/mbp").unwrap_err();
        assert!(error.contains("必须大于零"), "{error}");
        write(&dir, r#"{"default":8,"nodes":{"alice/mbp":0}}"#);
        assert!(background_limit(&dir, "alice/mbp").is_err());
        write(&dir, r#"{"default":"many"}"#);
        let error = background_limit(&dir, "alice/mbp").unwrap_err();
        assert!(error.contains("无效"), "{error}");
        write(&dir, r#"{"defaults":8}"#);
        assert!(background_limit(&dir, "alice/mbp").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn local_limits_snapshot_reads_the_config_once() {
        let dir = crate::test_util::scratch();
        std::fs::write(dir.join("device"), "mbp").unwrap();
        write(&dir, r#"{"default":8,"nodes":{"alice/mbp":6}}"#);
        let limits = LocalLimits::load(&dir);
        assert_eq!(limits.background("alice"), 6);
        assert_eq!(limits.background("bob"), 8);
        // 快照读完之后改盘不影响已取到的值：要改就走 /reload 重开。
        write(&dir, r#"{"default":3}"#);
        assert_eq!(limits.background("bob"), 8);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn broken_config_starts_no_local_background_job() {
        let dir = crate::test_util::scratch();
        std::fs::write(dir.join("device"), "mbp").unwrap();
        write(&dir, r#"{"default":0}"#);
        let limits = LocalLimits::load(&dir);
        assert!(limits.error().is_some());
        assert_eq!(limits.background("alice"), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
