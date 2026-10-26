//! 权限策略占位。真实工具批准在 `feat/permissions`（`permission_result`）。
//! 默认 `AllowAll`，不拦截任何调用。尚无调用方。
#![allow(dead_code)]

/// 某次工具调用是否放行。`feat/permissions` 再接 copilot 批准路径。
pub trait PermissionPolicy {
    fn allow(&self, tool: &str) -> bool;
}

/// 脚手架默认策略：全部允许。
#[derive(Debug, Default, Clone, Copy)]
pub struct AllowAll;

impl PermissionPolicy for AllowAll {
    fn allow(&self, _tool: &str) -> bool {
        true
    }
}

pub fn default_policy() -> AllowAll {
    AllowAll
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_all_permits_every_tool() {
        let policy = default_policy();
        assert!(policy.allow("shell"));
        assert!(PermissionPolicy::allow(&policy, "edit"));
        assert!(AllowAll.allow(""));
    }
}
