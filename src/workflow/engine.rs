//! Local API orchestration; model/preflight dependencies are injected, never Hub.

use super::model::WorkflowState;
use super::{
    LocalModel, ModelRequest, OfflinePreflight, PreflightRequest, WorkflowApi, WorkflowCommand,
    WorkflowError, WorkflowId, WorkflowRecord, WorkflowSnapshot, WorkflowStore, WorkflowSummary,
};

pub(crate) struct WorkflowEngine<S> {
    store: S,
}

pub(crate) fn in_memory_api() -> Box<dyn WorkflowApi> {
    Box::new(WorkflowEngine::new(
        super::store::MemoryWorkflowStore::default(),
    ))
}

impl<S: WorkflowStore> WorkflowEngine<S> {
    pub(crate) fn new(store: S) -> Self {
        Self { store }
    }

    fn read(&mut self, id: &WorkflowId) -> Result<WorkflowRecord, WorkflowError> {
        let mut record = self.store.load(id)?;
        let recovered = WorkflowState::recover(record.snapshot.clone())?;
        if recovered.snapshot() != &record.snapshot {
            let expected = record.snapshot.clone();
            record.snapshot = recovered.snapshot().clone();
            self.save(record.clone(), Some(&expected))?;
            return self.store.load(id);
        }
        Ok(record)
    }

    fn save(
        &mut self,
        mut record: WorkflowRecord,
        expected: Option<&WorkflowSnapshot>,
    ) -> Result<WorkflowSnapshot, WorkflowError> {
        record.summary.stage = record.snapshot.stage;
        record.summary.updated_at = crate::protocol::now_ms();
        let snapshot = record.snapshot.clone();
        self.store.save_if_current(record, expected)?;
        Ok(snapshot)
    }

    fn update(
        &mut self,
        mut record: WorkflowRecord,
        command: WorkflowCommand,
    ) -> Result<WorkflowSnapshot, WorkflowError> {
        let expected = record.snapshot.clone();
        let mut state = WorkflowState::restore(record.snapshot.clone())?;
        match &command {
            WorkflowCommand::ReviseRequirements { content, .. } => {
                if !content.is_object()
                    || content["request"]
                        .as_str()
                        .is_none_or(|s| s.trim().is_empty())
                    || content["workspace"].as_str().is_none()
                {
                    return Err(WorkflowError::InvalidState(
                        "requirements need request and workspace".into(),
                    ));
                }
                let path = content["workspace"]
                    .as_str()
                    .ok_or_else(|| WorkflowError::InvalidState("workspace missing".into()))?;
                let workspace = std::path::Path::new(path).canonicalize().map_err(|error| {
                    WorkflowError::Unavailable(format!("workspace cannot be opened: {error}"))
                })?;
                if !workspace.is_dir() {
                    return Err(WorkflowError::InvalidState(
                        "workspace must be a directory".into(),
                    ));
                }
                let mut content = content.clone();
                content["workspace"] = serde_json::json!(workspace);
                state.revise_requirements()?;
                record.requirements = Some(content);
            }
            WorkflowCommand::RevisePlan { content, .. } => {
                if !content.is_object() {
                    return Err(WorkflowError::InvalidState(
                        "plan must be a structured object".into(),
                    ));
                }
                state.revise_plan()?;
                record.plan = Some(content.clone());
            }
            WorkflowCommand::Cancel { .. } => state.cancel()?,
            _ => state.review(&command)?,
        }
        record.snapshot = state.snapshot().clone();
        self.save(record, Some(&expected))
    }

    pub(crate) async fn propose_plan(
        &mut self,
        id: &WorkflowId,
        model: &mut dyn LocalModel,
        schema: serde_json::Value,
    ) -> Result<WorkflowSnapshot, WorkflowError> {
        let record = self.read(id)?;
        if record.snapshot.stage != super::WorkflowStage::Designing {
            return Err(WorkflowError::InvalidState(
                "model planning requires G1 approval".into(),
            ));
        }
        let request = ModelRequest {
            prompt: "Produce a plan only. No approval, permission expansion or execution.".into(),
            input: record
                .requirements
                .clone()
                .ok_or_else(|| WorkflowError::InvalidState("requirements are missing".into()))?,
            output_schema: schema,
        };
        match model.complete(request).await {
            Ok(response) => self.update(
                record,
                WorkflowCommand::RevisePlan {
                    workflow_id: id.clone(),
                    content: response.output,
                },
            ),
            Err(error) => {
                let reason = format!("local model failed; no fallback: {error:?}");
                let mut state = WorkflowState::restore(record.snapshot.clone())?;
                let expected = record.snapshot.clone();
                state.block(&reason)?;
                let mut record = record;
                record.snapshot = state.snapshot().clone();
                self.save(record, Some(&expected))?;
                Err(WorkflowError::Blocked(reason))
            }
        }
    }

    pub(crate) fn preflight(
        &mut self,
        id: &WorkflowId,
        preflight: &mut dyn OfflinePreflight,
        request: &PreflightRequest,
    ) -> Result<WorkflowSnapshot, WorkflowError> {
        let mut record = self.read(id)?;
        if record.snapshot.stage != super::WorkflowStage::Queued {
            return Err(WorkflowError::InvalidState(
                "preflight requires queued G1/G2-approved work".into(),
            ));
        }
        let expected = record.snapshot.clone();
        let workspace = record
            .requirements
            .as_ref()
            .and_then(|r| r.get("workspace"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| WorkflowError::InvalidState("approved workspace is missing".into()))?;
        if std::path::Path::new(workspace) != request.workspace {
            return Err(WorkflowError::InvalidState(
                "preflight workspace differs from approved draft".into(),
            ));
        }
        let mut state = WorkflowState::restore(record.snapshot.clone())?;
        // No executor is called here. Even a claimed Enforced report cannot enable
        // real side effects until T7 supplies an actual execution sandbox.
        let result = match preflight.check(request) {
            Ok(report) => state.start_execution(&report),
            Err(error) => {
                state.block(&format!("offline preflight failed: {error:?}"))?;
                Err(error)
            }
        };
        if result.is_ok() {
            state.block("execution sandbox is not available; side effects remain blocked")?;
        }
        record.snapshot = state.snapshot().clone();
        let snapshot = self.save(record, Some(&expected))?;
        match result {
            Err(error) => Err(error),
            Ok(()) => Err(WorkflowError::Blocked(snapshot.blocked_reason.ok_or_else(
                || WorkflowError::InvalidState("blocked execution has no reason".into()),
            )?)),
        }
    }
}

impl<S: WorkflowStore> WorkflowApi for WorkflowEngine<S> {
    fn list(&mut self) -> Result<Vec<WorkflowSummary>, WorkflowError> {
        let ids: Vec<_> = self
            .store
            .list()?
            .into_iter()
            .map(|summary| summary.id)
            .collect();
        ids.iter()
            .map(|id| self.read(id).map(|record| record.summary))
            .collect()
    }

    fn load(&mut self, id: &WorkflowId) -> Result<WorkflowSnapshot, WorkflowError> {
        self.read(id).map(|record| record.snapshot)
    }

    fn inspect(&mut self, id: &WorkflowId) -> Result<WorkflowRecord, WorkflowError> {
        self.read(id)
    }

    fn dispatch(&mut self, command: WorkflowCommand) -> Result<WorkflowSnapshot, WorkflowError> {
        if let WorkflowCommand::StartDraft { request, workspace } = &command {
            if request.trim().is_empty() || request.len() > 64 * 1024 {
                return Err(WorkflowError::InvalidState(
                    "draft request is empty or too large".into(),
                ));
            }
            let workspace = workspace.canonicalize().map_err(|error| {
                WorkflowError::Unavailable(format!("workspace cannot be opened: {error}"))
            })?;
            if !workspace.is_dir() {
                return Err(WorkflowError::InvalidState(
                    "workspace must be a directory".into(),
                ));
            }
            let id = WorkflowId(crate::protocol::nid());
            let mut state = WorkflowState::new(id.clone())?;
            state.revise_requirements()?;
            return self.save(
                WorkflowRecord {
                    summary: WorkflowSummary {
                        id,
                        title: crate::agent::prompt::clip_head(request, 120),
                        stage: state.snapshot().stage,
                        updated_at: 0,
                    },
                    snapshot: state.snapshot().clone(),
                    requirements: Some(
                        serde_json::json!({"request":request, "workspace":workspace}),
                    ),
                    plan: None,
                    result: None,
                },
                None,
            );
        }
        let id = match &command {
            WorkflowCommand::ReviewRequirements { workflow_id, .. }
            | WorkflowCommand::ReviewPlan { workflow_id, .. }
            | WorkflowCommand::ReviewResult { workflow_id, .. }
            | WorkflowCommand::ReviseRequirements { workflow_id, .. }
            | WorkflowCommand::RevisePlan { workflow_id, .. }
            | WorkflowCommand::Cancel { workflow_id } => workflow_id,
            WorkflowCommand::StartDraft { .. } => {
                return Err(WorkflowError::InvalidState("invalid draft".into()))
            }
        };
        let record = self.read(id)?;
        self.update(record, command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::testing::FakeWorkflowStore;

    #[test]
    fn engine_delegates_reads_and_rejects_commands_without_writes() {
        let mut engine = WorkflowEngine::new(FakeWorkflowStore::default());
        assert!(engine.list().unwrap().is_empty());
        assert_eq!(
            engine.load(&WorkflowId("missing".into())),
            Err(WorkflowError::NotFound(WorkflowId("missing".into())))
        );
        assert!(matches!(
            engine.dispatch(WorkflowCommand::StartDraft {
                request: "mock".into(),
                workspace: "mock-workspace".into(),
            }),
            Err(WorkflowError::Unavailable(_))
        ));
        assert!(engine.list().unwrap().is_empty());
    }

    fn draft() -> (
        WorkflowEngine<super::super::store::MemoryWorkflowStore>,
        WorkflowId,
    ) {
        let mut engine = WorkflowEngine::new(super::super::store::MemoryWorkflowStore::default());
        let snapshot = engine
            .dispatch(WorkflowCommand::StartDraft {
                request: "mock request, no side effects".into(),
                workspace: std::env::current_dir().unwrap(),
            })
            .unwrap();
        (engine, snapshot.id)
    }

    fn g1(engine: &mut impl WorkflowApi, id: &WorkflowId) {
        engine
            .dispatch(WorkflowCommand::ReviewRequirements {
                workflow_id: id.clone(),
                version: 1,
                decision: super::super::ReviewDecision::Approve,
            })
            .unwrap();
    }

    #[tokio::test]
    async fn mock_g1_model_plan_g2_stops_at_persisted_isolation_block() {
        let (mut engine, id) = draft();
        let request = PreflightRequest {
            workspace: std::env::current_dir().unwrap().canonicalize().unwrap(),
            required_resources: vec!["model".into(), "runtime".into()],
        };
        let mut preflight = super::super::testing::FakeOfflinePreflight::default();
        assert!(engine.preflight(&id, &mut preflight, &request).is_err());
        assert!(preflight.requests.is_empty());
        g1(&mut engine, &id);
        let mut model = super::super::testing::FakeLocalModel::default();
        model.enqueue_response(Ok(super::super::ModelResponse {
            output: serde_json::json!({"tasks":[],"permissions":[]}),
        }));
        let snapshot = engine
            .propose_plan(&id, &mut model, serde_json::json!({"type":"object"}))
            .await
            .unwrap();
        assert_eq!(snapshot.stage, super::super::WorkflowStage::TaskReview);
        assert_eq!(model.requests.len(), 1);
        assert!(engine.preflight(&id, &mut preflight, &request).is_err());
        assert!(preflight.requests.is_empty());
        engine
            .dispatch(WorkflowCommand::ReviewPlan {
                workflow_id: id.clone(),
                version: 1,
                plan: super::super::ReviewDecision::Approve,
                permissions: super::super::ReviewDecision::Approve,
            })
            .unwrap();
        let mut preflight = crate::offline::LocalPreflight::from_observations(vec![
            super::super::ResourceCheck {
                resource: "model".into(),
                available: true,
                detail: Some("mock only".into()),
            },
            super::super::ResourceCheck {
                resource: "runtime".into(),
                available: true,
                detail: Some("mock only".into()),
            },
        ]);
        assert!(matches!(
            engine.preflight(&id, &mut preflight, &request),
            Err(WorkflowError::Blocked(_))
        ));
        let record = engine.inspect(&id).unwrap();
        assert_eq!(record.snapshot.stage, super::super::WorkflowStage::Blocked);
        assert!(record
            .snapshot
            .blocked_reason
            .unwrap()
            .contains(crate::offline::ISOLATION_CHECK_COMMAND));
        assert!(record.result.is_none());
        assert_eq!(
            engine.list().unwrap()[0].stage,
            super::super::WorkflowStage::Blocked
        );
    }

    #[tokio::test]
    async fn local_model_failure_has_no_fallback_and_requires_new_review() {
        let (mut engine, id) = draft();
        g1(&mut engine, &id);
        let mut model = super::super::testing::FakeLocalModel::default();
        assert!(
            matches!(engine.propose_plan(&id,&mut model,serde_json::json!({"type":"object"})).await,
            Err(WorkflowError::Blocked(reason)) if reason.contains("no fallback"))
        );
        assert_eq!(
            engine.load(&id).unwrap().stage,
            super::super::WorkflowStage::Blocked
        );
        assert_eq!(model.requests.len(), 1);
        let content = engine.inspect(&id).unwrap().requirements.unwrap();
        engine
            .dispatch(WorkflowCommand::ReviseRequirements {
                workflow_id: id.clone(),
                content,
            })
            .unwrap();
        let snapshot = engine.load(&id).unwrap();
        assert_eq!(snapshot.stage, super::super::WorkflowStage::SpecReview);
        assert_eq!(snapshot.requirements_version, Some(2));
        assert_eq!(snapshot.approved_requirements_version, None);
        assert!(engine
            .dispatch(WorkflowCommand::ReviewRequirements {
                workflow_id: id,
                version: 1,
                decision: super::super::ReviewDecision::Approve
            })
            .is_err());
    }

    #[test]
    fn claimed_isolation_does_not_create_execution_backend_or_replay_interruption() {
        let (mut engine, id) = draft();
        g1(&mut engine, &id);
        engine
            .dispatch(WorkflowCommand::RevisePlan {
                workflow_id: id.clone(),
                content: serde_json::json!({"invocations":[]}),
            })
            .unwrap();
        engine
            .dispatch(WorkflowCommand::ReviewPlan {
                workflow_id: id.clone(),
                version: 1,
                plan: super::super::ReviewDecision::Approve,
                permissions: super::super::ReviewDecision::Approve,
            })
            .unwrap();
        let request = PreflightRequest {
            workspace: std::env::current_dir().unwrap().canonicalize().unwrap(),
            required_resources: vec!["mock".into()],
        };
        let mut preflight = super::super::testing::FakeOfflinePreflight::default();
        preflight.report = super::super::PreflightReport {
            resources: vec![super::super::ResourceCheck {
                resource: "mock".into(),
                available: true,
                detail: None,
            }],
            isolation: super::super::IsolationAssessment::Enforced {
                evidence: "untrusted mock claim".into(),
            },
        };
        assert!(engine.preflight(&id, &mut preflight, &request).is_err());
        assert_eq!(
            engine.load(&id).unwrap().stage,
            super::super::WorkflowStage::Blocked
        );
        let mut record = engine.store.load(&id).unwrap();
        record.snapshot.stage = super::super::WorkflowStage::Executing;
        record.snapshot.blocked_reason = None;
        record.summary.stage = record.snapshot.stage;
        engine.store.save(record).unwrap();
        let recovered = engine.load(&id).unwrap();
        assert_eq!(recovered.stage, super::super::WorkflowStage::Blocked);
        assert!(recovered
            .blocked_reason
            .unwrap()
            .contains("automatic replay forbidden"));
        assert_eq!(
            engine.inspect(&id).unwrap().summary.stage,
            super::super::WorkflowStage::Blocked
        );
        engine
            .dispatch(WorkflowCommand::Cancel {
                workflow_id: id.clone(),
            })
            .unwrap();
        assert!(engine.preflight(&id, &mut preflight, &request).is_err());
    }

    #[tokio::test]
    async fn stale_model_plan_cannot_be_attached_to_newly_approved_requirements() {
        use super::super::store::FileWorkflowStore;
        struct UpdatingModel {
            root: std::path::PathBuf,
            id: WorkflowId,
        }
        impl LocalModel for UpdatingModel {
            fn complete<'a>(&'a mut self, _: ModelRequest) -> super::super::ModelFuture<'a> {
                Box::pin(async move {
                    let mut store = FileWorkflowStore::open(&self.root).unwrap();
                    let mut record = store.load(&self.id).unwrap();
                    let expected = record.snapshot.clone();
                    let mut state = WorkflowState::restore(expected.clone()).unwrap();
                    state.revise_requirements().unwrap();
                    state
                        .review(&WorkflowCommand::ReviewRequirements {
                            workflow_id: self.id.clone(),
                            version: 2,
                            decision: super::super::ReviewDecision::Approve,
                        })
                        .unwrap();
                    record.snapshot = state.snapshot().clone();
                    record.summary.stage = record.snapshot.stage;
                    record.requirements.as_mut().unwrap()["request"] =
                        serde_json::json!("changed while model was running");
                    store.save_if_current(record, Some(&expected)).unwrap();
                    Ok(super::super::ModelResponse {
                        output: serde_json::json!({"old_plan":true}),
                    })
                })
            }
        }
        let dir = super::super::testing::RepositoryTempDir::new();
        let mut engine = WorkflowEngine::new(FileWorkflowStore::open(&dir.0).unwrap());
        let snapshot = engine
            .dispatch(WorkflowCommand::StartDraft {
                request: "original".into(),
                workspace: std::env::current_dir().unwrap(),
            })
            .unwrap();
        g1(&mut engine, &snapshot.id);
        let mut model = UpdatingModel {
            root: dir.0.clone(),
            id: snapshot.id.clone(),
        };
        assert!(matches!(
            engine
                .propose_plan(
                    &snapshot.id,
                    &mut model,
                    serde_json::json!({"type":"object"})
                )
                .await,
            Err(WorkflowError::StaleVersion(_))
        ));
        let record = engine.inspect(&snapshot.id).unwrap();
        assert_eq!(record.snapshot.requirements_version, Some(2));
        assert_eq!(
            record.snapshot.stage,
            super::super::WorkflowStage::Designing
        );
        assert!(record.plan.is_none());
    }
}
