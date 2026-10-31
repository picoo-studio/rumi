//! In-process boundaries; no port may silently fall back to a remote provider.

use super::types::*;
use std::future::Future;
use std::pin::Pin;

/// Persistence port. Implementations own serialization and path validation.
pub(crate) trait WorkflowStore {
    fn list(&mut self) -> Result<Vec<WorkflowSummary>, WorkflowError>;
    fn load(&mut self, id: &WorkflowId) -> Result<WorkflowRecord, WorkflowError>;
    fn save(&mut self, record: WorkflowRecord) -> Result<(), WorkflowError>;
    fn save_if_current(
        &mut self,
        record: WorkflowRecord,
        expected: Option<&WorkflowSnapshot>,
    ) -> Result<(), WorkflowError> {
        let current = match self.load(&record.summary.id) {
            Ok(record) => Some(record.snapshot),
            Err(WorkflowError::NotFound(_)) => None,
            Err(error) => return Err(error),
        };
        if current.as_ref() != expected {
            return Err(WorkflowError::StaleVersion(
                "ledger changed since it was read".into(),
            ));
        }
        self.save(record)
    }
}

/// In-process local API boundary for the TUI and its mock tests.
pub(crate) trait WorkflowApi {
    fn list(&mut self) -> Result<Vec<WorkflowSummary>, WorkflowError>;
    fn load(&mut self, id: &WorkflowId) -> Result<WorkflowSnapshot, WorkflowError>;
    fn dispatch(&mut self, command: WorkflowCommand) -> Result<WorkflowSnapshot, WorkflowError>;
    fn inspect(&mut self, id: &WorkflowId) -> Result<WorkflowRecord, WorkflowError> {
        Err(WorkflowError::Unavailable(format!(
            "review artifacts unavailable for {}",
            id.0
        )))
    }
}

pub(crate) type ModelFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ModelResponse, ModelError>> + Send + 'a>>;

/// Local-only inference port; callers handle errors without remote fallback.
pub(crate) trait LocalModel: Send {
    fn complete<'a>(&'a mut self, request: ModelRequest) -> ModelFuture<'a>;
}

pub(crate) type ToolFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ToolResult, WorkflowError>> + Send + 'a>>;

/// Executes only a caller-authorized workflow invocation.
pub(crate) trait WorkflowToolExecutor: Send {
    fn execute<'a>(&'a mut self, invocation: ToolInvocation) -> ToolFuture<'a>;
}

/// Reports readiness and isolation evidence; it does not execute workflow tasks.
pub(crate) trait OfflinePreflight: Send {
    fn check(&mut self, request: &PreflightRequest) -> Result<PreflightReport, WorkflowError>;
}
