//! Shared workflow data, not implementation state.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct WorkflowId(pub(crate) String);

impl WorkflowId {
    pub(crate) fn validate(&self) -> Result<(), WorkflowError> {
        if self.0.is_empty()
            || self.0.len() > 128
            || !self
                .0
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        {
            return Err(WorkflowError::InvalidState("invalid workflow id".into()));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorkflowStage {
    Intake,
    Clarifying,
    SpecReview,
    Designing,
    TaskReview,
    Queued,
    Executing,
    Verifying,
    AcceptanceReview,
    Accepted,
    Blocked,
    Cancelled,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkflowSummary {
    pub id: WorkflowId,
    pub title: String,
    pub stage: WorkflowStage,
    pub updated_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkflowSnapshot {
    pub id: WorkflowId,
    pub stage: WorkflowStage,
    pub requirements_version: Option<u64>,
    pub approved_requirements_version: Option<u64>,
    pub plan_version: Option<u64>,
    pub approved_plan_version: Option<u64>,
    pub approved_permissions_version: Option<u64>,
    pub result_version: Option<u64>,
    pub accepted_result_version: Option<u64>,
    pub blocked_reason: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkflowRecord {
    pub summary: WorkflowSummary,
    pub snapshot: WorkflowSnapshot,
    pub requirements: Option<Value>,
    pub plan: Option<Value>,
    pub result: Option<Value>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReviewDecision {
    Approve,
    Reject,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WorkflowCommand {
    StartDraft {
        request: String,
        workspace: PathBuf,
    },
    ReviewRequirements {
        workflow_id: WorkflowId,
        version: u64,
        decision: ReviewDecision,
    },
    ReviewPlan {
        workflow_id: WorkflowId,
        version: u64,
        plan: ReviewDecision,
        permissions: ReviewDecision,
    },
    ReviewResult {
        workflow_id: WorkflowId,
        version: u64,
        decision: ReviewDecision,
    },
    ReviseRequirements {
        workflow_id: WorkflowId,
        content: Value,
    },
    RevisePlan {
        workflow_id: WorkflowId,
        content: Value,
    },
    Cancel {
        workflow_id: WorkflowId,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WorkflowError {
    NotFound(WorkflowId),
    InvalidState(String),
    StaleVersion(String),
    Blocked(String),
    Unavailable(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_cannot_escape_a_ledger_directory() {
        for value in ["", ".", "..", "../other", "/absolute", "a/b", "a\\b"] {
            assert!(WorkflowId(value.into()).validate().is_err(), "{value}");
        }
        assert!(WorkflowId("workflow_01-a".into()).validate().is_ok());
    }

    #[test]
    fn plan_and_permission_decisions_round_trip_independently() {
        let command = WorkflowCommand::ReviewPlan {
            workflow_id: WorkflowId("mock".into()),
            version: 2,
            plan: ReviewDecision::Approve,
            permissions: ReviewDecision::Reject,
        };
        let bytes = serde_json::to_vec(&command).unwrap();
        assert_eq!(
            serde_json::from_slice::<WorkflowCommand>(&bytes).unwrap(),
            command
        );
    }
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct ModelRequest {
    pub prompt: String,
    pub input: Value,
    pub output_schema: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct ModelResponse {
    pub output: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ModelError {
    InvalidConfiguration(String),
    Unavailable(String),
    TimedOut,
    HttpStatus(u16),
    InvalidResponse,
    ResponseTooLarge,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolInvocation {
    pub workflow_id: WorkflowId,
    pub task_id: String,
    pub approved_plan_version: u64,
    pub working_directory: PathBuf,
    pub allowed_paths: Vec<PathBuf>,
    pub tool_name: String,
    pub arguments: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct ToolResult {
    pub result: Value,
    pub exit_code: Option<i32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub(crate) struct PreflightRequest {
    pub workspace: PathBuf,
    pub required_resources: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResourceCheck {
    pub resource: String,
    pub available: bool,
    pub detail: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub(crate) enum IsolationAssessment {
    Unverified,
    Enforced { evidence: String },
    Blocked { reason: String },
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub(crate) struct PreflightReport {
    pub resources: Vec<ResourceCheck>,
    pub isolation: IsolationAssessment,
}
