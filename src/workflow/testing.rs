//! Test-only in-memory fakes. Unconfigured side effects fail closed.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;

use super::*;

#[derive(Default)]
pub(crate) struct FakeWorkflowApi {
    pub(crate) summaries: Vec<WorkflowSummary>,
    pub(crate) snapshots: HashMap<WorkflowId, WorkflowSnapshot>,
    pub(crate) commands: Vec<WorkflowCommand>,
    pub(crate) records: HashMap<WorkflowId, WorkflowRecord>,
    responses: VecDeque<Result<WorkflowSnapshot, WorkflowError>>,
}

impl FakeWorkflowApi {
    pub(crate) fn enqueue_response(&mut self, response: Result<WorkflowSnapshot, WorkflowError>) {
        self.responses.push_back(response);
    }
}

impl WorkflowApi for FakeWorkflowApi {
    fn inspect(&mut self, id: &WorkflowId) -> Result<WorkflowRecord, WorkflowError> {
        self.records
            .get(id)
            .cloned()
            .ok_or_else(|| WorkflowError::NotFound(id.clone()))
    }
    fn list(&mut self) -> Result<Vec<WorkflowSummary>, WorkflowError> {
        Ok(self.summaries.clone())
    }

    fn load(&mut self, id: &WorkflowId) -> Result<WorkflowSnapshot, WorkflowError> {
        self.snapshots
            .get(id)
            .cloned()
            .ok_or_else(|| WorkflowError::NotFound(id.clone()))
    }

    fn dispatch(&mut self, command: WorkflowCommand) -> Result<WorkflowSnapshot, WorkflowError> {
        self.commands.push(command);
        let response = self.responses.pop_front().unwrap_or_else(|| {
            Err(WorkflowError::Unavailable(
                "fake API has no configured command response".into(),
            ))
        });
        if let Ok(snapshot) = &response {
            self.snapshots.insert(snapshot.id.clone(), snapshot.clone());
            if let Some(record) = self.records.get_mut(&snapshot.id) {
                record.snapshot = snapshot.clone();
                record.summary.stage = snapshot.stage;
            }
            for summary in &mut self.summaries {
                if summary.id == snapshot.id {
                    summary.stage = snapshot.stage;
                }
            }
        }
        response
    }
}

#[derive(Default)]
pub(crate) struct FakeWorkflowStore {
    records: HashMap<WorkflowId, WorkflowRecord>,
}

pub(crate) struct RepositoryTempDir(pub(crate) PathBuf);

impl RepositoryTempDir {
    pub(crate) fn new() -> Self {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/local-workflow-tests")
            .join(format!("fixture-{}", crate::protocol::nid()));
        std::fs::create_dir_all(&path).expect("create repository-local test fixture");
        Self(path)
    }
}

impl Drop for RepositoryTempDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            eprintln!(
                "repository fixture cleanup failed for {}: {error}",
                self.0.display()
            );
        }
    }
}

impl WorkflowStore for FakeWorkflowStore {
    fn list(&mut self) -> Result<Vec<WorkflowSummary>, WorkflowError> {
        Ok(self
            .records
            .values()
            .map(|record| record.summary.clone())
            .collect())
    }

    fn load(&mut self, id: &WorkflowId) -> Result<WorkflowRecord, WorkflowError> {
        self.records
            .get(id)
            .cloned()
            .ok_or_else(|| WorkflowError::NotFound(id.clone()))
    }

    fn save(&mut self, record: WorkflowRecord) -> Result<(), WorkflowError> {
        self.records.insert(record.summary.id.clone(), record);
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct FakeLocalModel {
    pub(crate) requests: Vec<ModelRequest>,
    responses: VecDeque<Result<ModelResponse, ModelError>>,
}

impl FakeLocalModel {
    pub(crate) fn enqueue_response(&mut self, response: Result<ModelResponse, ModelError>) {
        self.responses.push_back(response);
    }
}

impl LocalModel for FakeLocalModel {
    fn complete<'a>(&'a mut self, request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            self.requests.push(request);
            self.responses.pop_front().unwrap_or_else(|| {
                Err(ModelError::Unavailable(
                    "fake model has no configured response".into(),
                ))
            })
        })
    }
}

#[derive(Default)]
pub(crate) struct FakeToolExecutor {
    pub(crate) invocations: Vec<ToolInvocation>,
    results: VecDeque<Result<ToolResult, WorkflowError>>,
}

impl FakeToolExecutor {
    pub(crate) fn enqueue_result(&mut self, result: Result<ToolResult, WorkflowError>) {
        self.results.push_back(result);
    }
}

impl WorkflowToolExecutor for FakeToolExecutor {
    fn execute<'a>(&'a mut self, invocation: ToolInvocation) -> ToolFuture<'a> {
        Box::pin(async move {
            self.invocations.push(invocation);
            self.results.pop_front().unwrap_or_else(|| {
                Err(WorkflowError::Blocked(
                    "fake executor denies unconfigured invocations".into(),
                ))
            })
        })
    }
}

pub(crate) struct FakeOfflinePreflight {
    pub(crate) requests: Vec<PreflightRequest>,
    pub(crate) report: PreflightReport,
}

impl Default for FakeOfflinePreflight {
    fn default() -> Self {
        Self {
            requests: Vec::new(),
            report: PreflightReport {
                resources: Vec::new(),
                isolation: IsolationAssessment::Blocked {
                    reason: "fake preflight has no isolation evidence".into(),
                },
            },
        }
    }
}

impl OfflinePreflight for FakeOfflinePreflight {
    fn check(&mut self, request: &PreflightRequest) -> Result<PreflightReport, WorkflowError> {
        self.requests.push(request.clone());
        Ok(self.report.clone())
    }
}

#[test]
fn fake_api_is_seeded_and_records_commands_without_external_io() {
    let id = WorkflowId("test-workflow".into());
    let summary = WorkflowSummary {
        id: id.clone(),
        title: "mock workflow".into(),
        stage: WorkflowStage::SpecReview,
        updated_at: 1,
    };
    let snapshot = WorkflowSnapshot {
        id: id.clone(),
        stage: WorkflowStage::SpecReview,
        requirements_version: Some(1),
        approved_requirements_version: None,
        plan_version: None,
        approved_plan_version: None,
        approved_permissions_version: None,
        result_version: None,
        accepted_result_version: None,
        blocked_reason: None,
    };
    let mut api = FakeWorkflowApi {
        summaries: vec![summary.clone()],
        snapshots: HashMap::from([(id.clone(), snapshot.clone())]),
        ..FakeWorkflowApi::default()
    };

    assert_eq!(api.list().unwrap(), vec![summary]);
    assert_eq!(api.load(&id).unwrap(), snapshot);
    assert_eq!(
        api.dispatch(WorkflowCommand::ReviewRequirements {
            workflow_id: id,
            version: 1,
            decision: ReviewDecision::Approve,
        }),
        Err(WorkflowError::Unavailable(
            "fake API has no configured command response".into()
        ))
    );
    assert_eq!(api.commands.len(), 1);
}

#[test]
fn fake_preflight_fails_closed_without_isolation_evidence() {
    let mut preflight = FakeOfflinePreflight::default();
    let report = preflight
        .check(&PreflightRequest {
            workspace: PathBuf::from("/mock/workspace"),
            required_resources: vec!["local-model".into()],
        })
        .unwrap();
    assert!(matches!(
        report.isolation,
        IsolationAssessment::Blocked { .. }
    ));
    assert_eq!(preflight.requests.len(), 1);
}

#[tokio::test]
async fn fake_model_and_executor_require_explicit_results() {
    let mut model = FakeLocalModel::default();
    let request = ModelRequest {
        prompt: "mock".into(),
        input: serde_json::Value::Null,
        output_schema: serde_json::Value::Null,
    };
    assert!(matches!(
        model.complete(request.clone()).await,
        Err(ModelError::Unavailable(_))
    ));
    model.enqueue_response(Ok(ModelResponse {
        output: serde_json::json!({"mock": true}),
    }));
    assert!(model.complete(request).await.is_ok());
    assert_eq!(model.requests.len(), 2);

    let mut executor = FakeToolExecutor::default();
    let invocation = ToolInvocation {
        workflow_id: WorkflowId("mock".into()),
        task_id: "one".into(),
        approved_plan_version: 1,
        working_directory: "mock".into(),
        allowed_paths: Vec::new(),
        tool_name: "mock".into(),
        arguments: serde_json::Value::Null,
    };
    assert!(matches!(
        executor.execute(invocation).await,
        Err(WorkflowError::Blocked(_))
    ));
    assert_eq!(executor.invocations.len(), 1);
}
