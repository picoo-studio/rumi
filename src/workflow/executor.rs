//! Exact, version-bound task policy. Real side effects have no execution backend.

use std::path::{Component, Path, PathBuf};

use super::{
    ToolFuture, ToolInvocation, ToolResult, WorkflowError, WorkflowRecord, WorkflowStage,
    WorkflowStore, WorkflowToolExecutor,
};

pub(crate) struct LocalExecutor<S: WorkflowStore = super::store::MemoryWorkflowStore> {
    store: S,
}

pub(crate) struct WorkflowPolicy<'a> {
    pub record: &'a WorkflowRecord,
    pub invocation: &'a ToolInvocation,
}

impl crate::agent::perm::PermissionPolicy for WorkflowPolicy<'_> {
    fn allow(&self, name: &str) -> bool {
        name == self.invocation.tool_name
            && LocalExecutor::<super::store::MemoryWorkflowStore>::authorize(
                self.record,
                self.invocation,
            )
            .is_ok()
    }
}

impl Default for LocalExecutor {
    fn default() -> Self {
        Self::new(super::store::MemoryWorkflowStore::default())
    }
}

impl<S: WorkflowStore> LocalExecutor<S> {
    pub(crate) fn new(store: S) -> Self {
        Self { store }
    }

    pub(crate) fn authorize(
        record: &WorkflowRecord,
        invocation: &ToolInvocation,
    ) -> Result<(), WorkflowError> {
        super::model::WorkflowState::restore(record.snapshot.clone())?;
        let snapshot = &record.snapshot;
        let deny = |reason: &str| WorkflowError::Blocked(reason.into());
        if snapshot.id != invocation.workflow_id
            || snapshot.stage != WorkflowStage::Executing
            || snapshot.requirements_version != snapshot.approved_requirements_version
            || snapshot.plan_version != Some(invocation.approved_plan_version)
            || snapshot.plan_version != snapshot.approved_plan_version
            || snapshot.plan_version != snapshot.approved_permissions_version
        {
            return Err(deny(
                "task requires current G1, G2 plan and permission approvals in Executing",
            ));
        }
        let approved: Vec<ToolInvocation> = serde_json::from_value(
            record
                .plan
                .as_ref()
                .and_then(|plan| plan.get("invocations"))
                .cloned()
                .ok_or_else(|| deny("approved task list is missing"))?,
        )
        .map_err(|error| deny(&format!("invalid approved task list: {error}")))?;
        let mut ids = std::collections::HashSet::new();
        if approved.iter().any(|task| {
            task.task_id.trim().is_empty()
                || !ids.insert(&task.task_id)
                || task.workflow_id != snapshot.id
                || task.approved_plan_version != invocation.approved_plan_version
        }) {
            return Err(deny("approved tasks have invalid identities or versions"));
        }
        if !approved.iter().any(|task| task == invocation) {
            return Err(deny(
                "invocation differs from the exact approved task, arguments or path grants",
            ));
        }
        let workspace = record
            .requirements
            .as_ref()
            .and_then(|r| r.get("workspace"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| deny("approved workspace missing"))?;
        let root = normalized_existing(Path::new(workspace))?;
        let cwd = normalized_existing(&invocation.working_directory)?;
        if !cwd.is_dir() || !cwd.starts_with(&root) {
            return Err(deny("task cwd escapes approved workspace"));
        }
        for path in &invocation.allowed_paths {
            if !normalized_existing(path)?.starts_with(&root) {
                return Err(deny("path grant escapes approved workspace"));
            }
        }
        // Only a fixed pure tool is runnable. Unknown/process/write tools cannot
        // gain authority from a model-produced isolation report or allowlist.
        if invocation.tool_name != crate::agent::tools::workflow::PURE_TOOL {
            return Err(deny("real tool side effects blocked: T1 public egress denial unverified; bash scripts/test-local-isolation.sh"));
        }
        Ok(())
    }
}

fn normalized_existing(path: &Path) -> Result<PathBuf, WorkflowError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(WorkflowError::Blocked(
            "path must be absolute without parent traversal".into(),
        ));
    }
    let canonical = path.canonicalize().map_err(|error| {
        WorkflowError::Unavailable(format!("approved path unavailable: {error}"))
    })?;
    // A private stable workspace remains required; reject symlink aliases and
    // spelling changes instead of broadening a user's explicit path grants.
    if canonical != path {
        return Err(WorkflowError::Blocked(
            "symlink/alias path is not an exact canonical grant".into(),
        ));
    }
    Ok(canonical)
}

impl<S: WorkflowStore + Send> WorkflowToolExecutor for LocalExecutor<S> {
    fn execute<'a>(&'a mut self, invocation: ToolInvocation) -> ToolFuture<'a> {
        Box::pin(async move {
            let record = self.store.load(&invocation.workflow_id)?;
            Self::authorize(&record, &invocation)?;
            let policy = WorkflowPolicy {
                record: &record,
                invocation: &invocation,
            };
            if !crate::agent::perm::PermissionPolicy::allow(&policy, &invocation.tool_name) {
                return Err(WorkflowError::Blocked("workflow tool policy denied".into()));
            }
            let registry = crate::agent::tools::workflow::registry();
            let tool = registry
                .get(&invocation.tool_name)
                .ok_or_else(|| WorkflowError::Blocked("workflow tool is not registered".into()))?;
            let result = tool.call(&invocation.arguments).map_err(|error| {
                WorkflowError::InvalidState(format!("workflow tool failed: {error}"))
            })?;
            Ok(ToolResult {
                result,
                exit_code: None,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{ReviewDecision, WorkflowCommand, WorkflowId, WorkflowSummary};
    use serde_json::json;

    fn approved() -> (WorkflowRecord, ToolInvocation) {
        let id = WorkflowId("policy".into());
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let invocation = ToolInvocation {
            workflow_id: id.clone(),
            task_id: "task1".into(),
            approved_plan_version: 1,
            working_directory: cwd.clone(),
            allowed_paths: vec![cwd.clone()],
            tool_name: crate::agent::tools::workflow::PURE_TOOL.into(),
            arguments: json!({"text":"proof"}),
        };
        let mut state = super::super::model::WorkflowState::new(id.clone()).unwrap();
        state.revise_requirements().unwrap();
        state
            .review(&WorkflowCommand::ReviewRequirements {
                workflow_id: id.clone(),
                version: 1,
                decision: ReviewDecision::Approve,
            })
            .unwrap();
        state.revise_plan().unwrap();
        state
            .review(&WorkflowCommand::ReviewPlan {
                workflow_id: id.clone(),
                version: 1,
                plan: ReviewDecision::Approve,
                permissions: ReviewDecision::Approve,
            })
            .unwrap();
        state
            .start_execution(&super::super::PreflightReport {
                resources: vec![super::super::ResourceCheck {
                    resource: "mock-only".into(),
                    available: true,
                    detail: None,
                }],
                isolation: super::super::IsolationAssessment::Enforced {
                    evidence: "mock state transition, NOT OS isolation".into(),
                },
            })
            .unwrap();
        let record = WorkflowRecord {
            summary: WorkflowSummary {
                id,
                title: "test".into(),
                stage: WorkflowStage::Executing,
                updated_at: 0,
            },
            snapshot: state.snapshot().clone(),
            requirements: Some(json!({"workspace":cwd})),
            plan: Some(json!({"invocations":[invocation]})),
            result: None,
        };
        (record, invocation)
    }

    #[tokio::test]
    async fn default_denies_and_exact_approved_pure_tool_returns_actual_output() {
        let (record, invocation) = approved();
        assert!(LocalExecutor::default()
            .execute(invocation.clone())
            .await
            .is_err());
        let mut store = super::super::store::MemoryWorkflowStore::default();
        store.save(record).unwrap();
        let result = LocalExecutor::new(store).execute(invocation).await.unwrap();
        assert_eq!(result.result, json!({"text":"proof"}));
        assert_eq!(result.exit_code, None);
    }

    #[test]
    fn altered_task_version_arguments_cwd_paths_and_cancelled_are_rejected() {
        let (record, invocation) = approved();
        let mutations: Vec<Box<dyn Fn(&mut ToolInvocation)>> = vec![
            Box::new(|call| call.workflow_id = WorkflowId("other".into())),
            Box::new(|call| call.task_id = "other".into()),
            Box::new(|call| call.approved_plan_version = 2),
            Box::new(|call| call.arguments = json!({"text":"changed"})),
            Box::new(|call| call.working_directory = "/".into()),
            Box::new(|call| call.allowed_paths.push("/".into())),
        ];
        for mutate in mutations {
            let mut call = invocation.clone();
            mutate(&mut call);
            assert!(
                LocalExecutor::<super::super::store::MemoryWorkflowStore>::authorize(
                    &record, &call
                )
                .is_err()
            );
        }
        for stage in [
            WorkflowStage::Queued,
            WorkflowStage::Cancelled,
            WorkflowStage::Blocked,
        ] {
            let mut record = record.clone();
            record.snapshot.stage = stage;
            assert!(
                LocalExecutor::<super::super::store::MemoryWorkflowStore>::authorize(
                    &record,
                    &invocation
                )
                .is_err()
            );
        }
    }

    #[test]
    fn even_approved_side_effects_and_symlink_or_outside_grants_are_blocked() {
        let (mut record, mut call) = approved();
        for path in [
            std::path::PathBuf::from("/"),
            call.working_directory.join("../rumi"),
        ] {
            call.allowed_paths = vec![path];
            record.plan = Some(json!({"invocations":[call]}));
            assert!(
                LocalExecutor::<super::super::store::MemoryWorkflowStore>::authorize(
                    &record, &call
                )
                .is_err()
            );
        }
        let (mut record, mut call) = approved();
        call.tool_name = "shell".into();
        record.plan = Some(json!({"invocations":[call]}));
        assert!(
            matches!(LocalExecutor::<super::super::store::MemoryWorkflowStore>::authorize(&record, &call), Err(WorkflowError::Blocked(reason)) if reason.contains("public egress"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_legacy_allow_all_cannot_expand_workflow_policy() {
        let dir = super::super::testing::RepositoryTempDir::new();
        let (mut record, mut call) = approved();
        std::os::unix::fs::symlink(&call.working_directory, dir.0.join("alias")).unwrap();
        call.allowed_paths = vec![dir.0.join("alias")];
        record.plan = Some(json!({"invocations":[call]}));
        let policy = WorkflowPolicy {
            record: &record,
            invocation: &call,
        };
        assert!(!crate::agent::perm::PermissionPolicy::allow(
            &policy,
            &call.tool_name
        ));
        assert!(crate::agent::tools::workflow::registry()
            .definitions(&policy)
            .is_empty());
        assert!(crate::agent::perm::PermissionPolicy::allow(
            &crate::agent::perm::default_policy(),
            "shell"
        ));
        assert!(!crate::agent::perm::PermissionPolicy::allow(
            &policy, "shell"
        ));
    }

    #[tokio::test]
    async fn cancellation_and_plan_revision_are_read_again_before_each_call() {
        let (record, call) = approved();
        let mut store = super::super::store::MemoryWorkflowStore::default();
        store.save(record.clone()).unwrap();
        let mut executor = LocalExecutor::new(store);
        assert!(executor.execute(call.clone()).await.is_ok());
        let mut state =
            super::super::model::WorkflowState::restore(record.snapshot.clone()).unwrap();
        state.cancel().unwrap();
        let mut cancelled = record.clone();
        cancelled.snapshot = state.snapshot().clone();
        cancelled.summary.stage = WorkflowStage::Cancelled;
        executor.store.save(cancelled).unwrap();
        assert!(executor.execute(call.clone()).await.is_err());
        let mut store = super::super::store::MemoryWorkflowStore::default();
        store.save(record.clone()).unwrap();
        let mut executor = LocalExecutor::new(store);
        let mut revised = record;
        revised.snapshot.stage = WorkflowStage::Queued;
        let mut state =
            super::super::model::WorkflowState::restore(revised.snapshot.clone()).unwrap();
        state.revise_plan().unwrap();
        revised.snapshot = state.snapshot().clone();
        revised.summary.stage = WorkflowStage::TaskReview;
        executor.store.save(revised).unwrap();
        assert!(executor.execute(call).await.is_err());
    }
}
