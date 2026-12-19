//! shell 工具的超时设置。
//!
//! 只约束单条命令最多跑多久，属于工具参数而不是执行刹车：没有它，一条挂住的
//! 命令会连取消都送不进去。执行端的总耗时刹车已移除；连续重复失败保护由
//! `repeat_guard` 按结构化信号处理，这里不再有对应的兜底。

use crate::agent::model_gateway::ChatConfig;

pub(crate) const DEFAULT_SHELL_TIMEOUT_SECS: u64 = 60;
pub(crate) const DEFAULT_SHELL_TIMEOUT_MAX_SECS: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShellTimeoutSettings {
    pub default_secs: u64,
    pub max_secs: u64,
}

impl Default for ShellTimeoutSettings {
    fn default() -> Self {
        Self {
            default_secs: DEFAULT_SHELL_TIMEOUT_SECS,
            max_secs: DEFAULT_SHELL_TIMEOUT_MAX_SECS,
        }
    }
}

impl ShellTimeoutSettings {
    pub(crate) fn from_config(config: &ChatConfig) -> Self {
        let mut settings = Self {
            default_secs: config.shell_timeout_secs,
            max_secs: config.shell_timeout_max_secs,
        };
        settings.clamp();
        settings
    }

    fn clamp(&mut self) {
        if self.default_secs == 0 {
            self.default_secs = DEFAULT_SHELL_TIMEOUT_SECS;
        }
        if self.max_secs == 0 {
            self.max_secs = DEFAULT_SHELL_TIMEOUT_MAX_SECS;
        }
        if self.max_secs < self.default_secs {
            self.default_secs = DEFAULT_SHELL_TIMEOUT_SECS;
            self.max_secs = DEFAULT_SHELL_TIMEOUT_MAX_SECS;
        }
    }
}
