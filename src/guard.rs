//! 内置护栏：`search` / `list` 拒绝扫描整个家目录（及其祖先，如 `/`、`/Users`）。
//!
//! cwd 是家目录（headless 轮次、在 `~` 里起的会话）且不给 `path` 时，这两条工具会走全盘，
//! 扫进 `~/Library/...` 里其它 App 的数据 → macOS 逐个弹 TCC 授权框（`SystemPolicyAppDataDetailed`），
//! 既吵又慢。这条规则在工具层做，不靠提示词：路径落到家目录或它的祖先就拒，并告诉模型给具体 `path`。

use std::path::Path;

use rig_core::completion::ToolAnnotations;
use rig_core::tool::{Tool, ToolContext, ToolExecutionError, Touches};
use rig_tools::workspace::Root;
use rig_tools::{List, ListArgs, Search, SearchArgs};

/// `resolved` 是不是家目录本身或它的祖先（`/`、`/Users` 这类会扫遍全盘）。
fn hits_home(resolved: &Path, home: Option<&Path>) -> bool {
    resolved == Path::new("/") || home.is_some_and(|h| resolved == h || h.starts_with(resolved))
}

/// 有效路径落在禁区就拒，返回给模型可读的提示（让它显式给 `path` 重试）。
fn guard(root: &Root, path: Option<&str>) -> Result<(), ToolExecutionError> {
    let resolved = root.resolve(path.unwrap_or("."));
    let home = std::env::var("HOME").ok().filter(|s| !s.is_empty()).map(std::path::PathBuf::from);
    if !hits_home(&resolved, home.as_deref()) { return Ok(()); }
    Err(ToolExecutionError::invalid_args(format!(
        "拒绝扫描整个家目录（{}）：会扫进 ~/Library 等其它 App 的数据并触发 macOS 授权弹窗。请显式给 path（如 ~/.rumi、~/tmp 或具体目标目录/文件）。",
        resolved.display()
    )))
}

/// `search` 的护栏版：参数、描述、footprint 同 [`Search`]，只在路径是家目录（或祖先）时拒绝。
#[derive(Clone, Debug)]
pub struct GuardedSearch(pub Search);

impl Tool for GuardedSearch {
    const NAME: &'static str = "search";
    type Args = SearchArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String { self.0.description() }
    fn parameters(&self) -> serde_json::Value { self.0.parameters() }
    fn annotations(&self) -> ToolAnnotations { self.0.annotations() }
    fn footprint(&self, args: &SearchArgs) -> Touches { self.0.footprint(args) }

    async fn call(&self, context: &mut ToolContext, args: SearchArgs) -> Result<String, ToolExecutionError> {
        guard(&self.0.root, args.path.as_deref())?;
        self.0.call(context, args).await
    }
}

/// `list` 的护栏版；与 [`GuardedSearch`] 同一规则。
#[derive(Clone, Debug)]
pub struct GuardedList(pub List);

impl Tool for GuardedList {
    const NAME: &'static str = "list";
    type Args = ListArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String { self.0.description() }
    fn parameters(&self) -> serde_json::Value { self.0.parameters() }
    fn annotations(&self) -> ToolAnnotations { self.0.annotations() }
    fn footprint(&self, args: &ListArgs) -> Touches { self.0.footprint(args) }

    async fn call(&self, context: &mut ToolContext, args: ListArgs) -> Result<String, ToolExecutionError> {
        guard(&self.0.root, args.path.as_deref())?;
        self.0.call(context, args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn hits_home_covers_home_and_ancestors_not_subdirs() {
        let home = PathBuf::from("/Users/briefguo");
        assert!(hits_home(&home, Some(&home)), "家目录本身");
        assert!(hits_home(Path::new("/"), Some(&home)), "根目录会扫遍全盘");
        assert!(hits_home(Path::new("/Users"), Some(&home)), "家目录的父目录");
        assert!(!hits_home(&home.join(".rumi"), Some(&home)), "家目录下的子目录是可以的");
        assert!(!hits_home(&home.join("tmp"), Some(&home)));
        assert!(!hits_home(Path::new("/tmp"), Some(&home)), "家目录外");
        assert!(!hits_home(&home, None), "无 HOME 不拦");
    }
}
