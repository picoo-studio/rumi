//! 变更类本地工具的守卫版：`write` / `edit` / `delete` 执行前先问用户（默认开），
//! 放行后先记撤销快照再交给 rig-tools 原实现；`shell` 的动态工具在 `guard.rs` 里同样先问。

use rig_core::completion::ToolAnnotations;
use rig_core::tool::{Tool, ToolContext, ToolExecutionError, Touches};
use rig_tools::{Delete, DeleteArgs, Edit, EditArgs, Write, WriteArgs};

use crate::approval::Approval;
use crate::undo::Undo;

fn snap_err(e: String) -> ToolExecutionError { ToolExecutionError::invalid_args(format!("无法记录撤销快照，操作未执行：{e}")) }

#[derive(Clone)]
pub(crate) struct GuardedWrite { pub inner: Write, pub approval: Approval, pub undo: Undo }

impl Tool for GuardedWrite {
    const NAME: &'static str = "write";
    type Args = WriteArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String { self.inner.description() }
    fn parameters(&self) -> serde_json::Value { self.inner.parameters() }
    fn annotations(&self) -> ToolAnnotations { self.inner.annotations() }
    fn footprint(&self, args: &WriteArgs) -> Touches { self.inner.footprint(args) }

    async fn call(&self, context: &mut ToolContext, args: WriteArgs) -> Result<String, ToolExecutionError> {
        let path = self.inner.root.resolve(&args.path);
        self.approval.ask("允许写入文件？", &path.to_string_lossy()).await?;
        self.undo.snapshot(&path).map_err(snap_err)?;
        self.inner.call(context, args).await
    }
}

#[derive(Clone)]
pub(crate) struct GuardedEdit { pub inner: Edit, pub approval: Approval, pub undo: Undo }

impl Tool for GuardedEdit {
    const NAME: &'static str = "edit";
    type Args = EditArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String { self.inner.description() }
    fn parameters(&self) -> serde_json::Value { self.inner.parameters() }
    fn annotations(&self) -> ToolAnnotations { self.inner.annotations() }
    fn footprint(&self, args: &EditArgs) -> Touches { self.inner.footprint(args) }

    async fn call(&self, context: &mut ToolContext, args: EditArgs) -> Result<String, ToolExecutionError> {
        let path = self.inner.root.resolve(&args.path);
        self.approval.ask("允许修改文件？", &path.to_string_lossy()).await?;
        self.undo.snapshot(&path).map_err(snap_err)?;
        self.inner.call(context, args).await
    }
}

#[derive(Clone)]
pub(crate) struct GuardedDelete { pub inner: Delete, pub approval: Approval, pub undo: Undo }

impl Tool for GuardedDelete {
    const NAME: &'static str = "delete";
    type Args = DeleteArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String { self.inner.description() }
    fn parameters(&self) -> serde_json::Value { self.inner.parameters() }
    fn annotations(&self) -> ToolAnnotations { self.inner.annotations() }
    fn footprint(&self, args: &DeleteArgs) -> Touches { self.inner.footprint(args) }

    async fn call(&self, context: &mut ToolContext, args: DeleteArgs) -> Result<String, ToolExecutionError> {
        let path = self.inner.root.resolve(&args.path);
        self.approval.ask("允许删除文件？", &path.to_string_lossy()).await?;
        self.undo.snapshot(&path).map_err(snap_err)?;
        self.inner.call(context, args).await
    }
}
