//! In-memory version and approval rules. No execution or persistence occurs here.

use super::{
    IsolationAssessment, PreflightReport, ReviewDecision, WorkflowCommand, WorkflowError,
    WorkflowId, WorkflowSnapshot, WorkflowStage,
};

pub(crate) struct WorkflowState {
    snapshot: WorkflowSnapshot,
}

impl WorkflowState {
    pub(crate) fn new(id: WorkflowId) -> Result<Self, WorkflowError> {
        id.validate()?;
        Ok(Self {
            snapshot: WorkflowSnapshot {
                id,
                stage: WorkflowStage::Intake,
                requirements_version: None,
                approved_requirements_version: None,
                plan_version: None,
                approved_plan_version: None,
                approved_permissions_version: None,
                result_version: None,
                accepted_result_version: None,
                blocked_reason: None,
            },
        })
    }

    pub(crate) fn restore(snapshot: WorkflowSnapshot) -> Result<Self, WorkflowError> {
        validate_snapshot(&snapshot)?;
        Ok(Self { snapshot })
    }

    pub(crate) fn snapshot(&self) -> &WorkflowSnapshot {
        &self.snapshot
    }

    pub(crate) fn revise_requirements(&mut self) -> Result<(), WorkflowError> {
        self.ensure_mutable()?;
        let version = next_version(self.snapshot.requirements_version)?;
        self.snapshot.requirements_version = Some(version);
        self.snapshot.approved_requirements_version = None;
        self.snapshot.approved_plan_version = None;
        self.snapshot.approved_permissions_version = None;
        self.snapshot.accepted_result_version = None;
        self.snapshot.stage = WorkflowStage::SpecReview;
        self.snapshot.blocked_reason = None;
        Ok(())
    }

    pub(crate) fn revise_plan(&mut self) -> Result<(), WorkflowError> {
        self.ensure_mutable()?;
        if !requirements_approved(&self.snapshot) {
            return Err(WorkflowError::InvalidState("G1 is not approved".into()));
        }
        self.snapshot.plan_version = Some(next_version(self.snapshot.plan_version)?);
        self.snapshot.approved_plan_version = None;
        self.snapshot.approved_permissions_version = None;
        self.snapshot.accepted_result_version = None;
        self.snapshot.stage = WorkflowStage::TaskReview;
        self.snapshot.blocked_reason = None;
        Ok(())
    }

    pub(crate) fn transition(&mut self, next: WorkflowStage) -> Result<(), WorkflowError> {
        use WorkflowStage::*;
        let allowed = matches!(
            (self.snapshot.stage, next),
            (Intake, Clarifying) | (Queued, Executing) | (Executing, Verifying)
        );
        // Execution requires a preflight report, not a bare stage assignment.
        if !allowed || next == Executing {
            return Err(WorkflowError::InvalidState(
                "illegal workflow transition".into(),
            ));
        }
        let mut snapshot = self.snapshot.clone();
        snapshot.stage = next;
        validate_snapshot(&snapshot)?;
        self.snapshot = snapshot;
        Ok(())
    }

    pub(crate) fn start_execution(
        &mut self,
        report: &PreflightReport,
    ) -> Result<(), WorkflowError> {
        if self.snapshot.stage != WorkflowStage::Queued || !plan_approved(&self.snapshot) {
            return Err(WorkflowError::InvalidState(
                "execution requires current G1/G2 approvals".into(),
            ));
        }
        let missing: Vec<_> = report
            .resources
            .iter()
            .filter(|resource| !resource.available)
            .map(|resource| resource.resource.as_str())
            .collect();
        let reason = if report.resources.is_empty() {
            Some("offline resource preflight is empty".into())
        } else if !missing.is_empty() {
            Some(format!("missing offline resources: {}", missing.join(", ")))
        } else {
            match &report.isolation {
                IsolationAssessment::Enforced { evidence } if !evidence.trim().is_empty() => None,
                IsolationAssessment::Blocked { reason } => Some(reason.clone()),
                _ => Some("network isolation has no verified evidence".into()),
            }
        };
        if let Some(reason) = reason {
            self.block(&reason)?;
            return Err(WorkflowError::Blocked(reason));
        }
        self.snapshot.stage = WorkflowStage::Executing;
        Ok(())
    }

    pub(crate) fn publish_result(&mut self) -> Result<(), WorkflowError> {
        if self.snapshot.stage != WorkflowStage::Verifying || !plan_approved(&self.snapshot) {
            return Err(WorkflowError::InvalidState(
                "result requires a verified execution stage".into(),
            ));
        }
        self.snapshot.result_version = Some(next_version(self.snapshot.result_version)?);
        self.snapshot.accepted_result_version = None;
        self.snapshot.stage = WorkflowStage::AcceptanceReview;
        Ok(())
    }

    pub(crate) fn block(&mut self, reason: &str) -> Result<(), WorkflowError> {
        if reason.trim().is_empty()
            || matches!(
                self.snapshot.stage,
                WorkflowStage::Accepted | WorkflowStage::Cancelled
            )
        {
            return Err(WorkflowError::InvalidState(
                "invalid blocking reason or terminal state".into(),
            ));
        }
        self.snapshot.stage = WorkflowStage::Blocked;
        self.snapshot.blocked_reason = Some(reason.into());
        Ok(())
    }

    pub(crate) fn cancel(&mut self) -> Result<(), WorkflowError> {
        if matches!(
            self.snapshot.stage,
            WorkflowStage::Accepted | WorkflowStage::Cancelled
        ) {
            return Err(WorkflowError::InvalidState(
                "terminal workflow cannot be cancelled".into(),
            ));
        }
        self.snapshot.stage = WorkflowStage::Cancelled;
        self.snapshot.blocked_reason = None;
        Ok(())
    }

    /// Recovery never restarts work whose side effects are unknown.
    pub(crate) fn recover(snapshot: WorkflowSnapshot) -> Result<Self, WorkflowError> {
        let mut state = Self::restore(snapshot)?;
        if matches!(
            state.snapshot.stage,
            WorkflowStage::Executing | WorkflowStage::Verifying
        ) {
            state
                .block("interrupted execution: side effects unknown; automatic replay forbidden")?;
        }
        Ok(state)
    }

    pub(crate) fn review(&mut self, command: &WorkflowCommand) -> Result<(), WorkflowError> {
        self.ensure_mutable()?;
        let (id, version, current, stage) = match command {
            WorkflowCommand::ReviewRequirements {
                workflow_id,
                version,
                ..
            } => (
                workflow_id,
                *version,
                self.snapshot.requirements_version,
                WorkflowStage::SpecReview,
            ),
            WorkflowCommand::ReviewPlan {
                workflow_id,
                version,
                ..
            } => (
                workflow_id,
                *version,
                self.snapshot.plan_version,
                WorkflowStage::TaskReview,
            ),
            WorkflowCommand::ReviewResult {
                workflow_id,
                version,
                ..
            } => (
                workflow_id,
                *version,
                self.snapshot.result_version,
                WorkflowStage::AcceptanceReview,
            ),
            WorkflowCommand::StartDraft { .. }
            | WorkflowCommand::ReviseRequirements { .. }
            | WorkflowCommand::RevisePlan { .. }
            | WorkflowCommand::Cancel { .. } => {
                return Err(WorkflowError::InvalidState(
                    "draft creation is not a review".into(),
                ))
            }
        };
        if id != &self.snapshot.id {
            return Err(WorkflowError::NotFound(id.clone()));
        }
        if current != Some(version) {
            return Err(WorkflowError::StaleVersion(
                "review version is not current".into(),
            ));
        }
        if self.snapshot.stage != stage {
            return Err(WorkflowError::InvalidState(
                "review is not at its gate".into(),
            ));
        }
        match command {
            WorkflowCommand::ReviewRequirements { decision, .. } => {
                self.snapshot.approved_requirements_version = approved(*decision, version);
                if *decision == ReviewDecision::Approve {
                    self.snapshot.stage = WorkflowStage::Designing;
                }
            }
            WorkflowCommand::ReviewPlan {
                plan, permissions, ..
            } => {
                if !requirements_approved(&self.snapshot) {
                    return Err(WorkflowError::InvalidState("G1 is not approved".into()));
                }
                self.snapshot.approved_plan_version = approved(*plan, version);
                self.snapshot.approved_permissions_version = approved(*permissions, version);
                if plan_approved(&self.snapshot) {
                    self.snapshot.stage = WorkflowStage::Queued;
                }
            }
            WorkflowCommand::ReviewResult { decision, .. } => {
                if !plan_approved(&self.snapshot) {
                    return Err(WorkflowError::InvalidState("G2 is not approved".into()));
                }
                self.snapshot.accepted_result_version = approved(*decision, version);
                if *decision == ReviewDecision::Approve {
                    self.snapshot.stage = WorkflowStage::Accepted;
                }
            }
            WorkflowCommand::StartDraft { .. }
            | WorkflowCommand::ReviseRequirements { .. }
            | WorkflowCommand::RevisePlan { .. }
            | WorkflowCommand::Cancel { .. } => {
                return Err(WorkflowError::InvalidState(
                    "draft creation is not a review".into(),
                ));
            }
        }
        Ok(())
    }

    fn ensure_mutable(&self) -> Result<(), WorkflowError> {
        if matches!(
            self.snapshot.stage,
            WorkflowStage::Accepted
                | WorkflowStage::Cancelled
                | WorkflowStage::Executing
                | WorkflowStage::Verifying
        ) {
            return Err(WorkflowError::InvalidState(
                "state does not permit revision or review".into(),
            ));
        }
        Ok(())
    }
}

fn next_version(version: Option<u64>) -> Result<u64, WorkflowError> {
    version
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| WorkflowError::InvalidState("version overflow".into()))
}

fn approved(decision: ReviewDecision, version: u64) -> Option<u64> {
    (decision == ReviewDecision::Approve).then_some(version)
}

fn requirements_approved(snapshot: &WorkflowSnapshot) -> bool {
    snapshot.requirements_version.is_some()
        && snapshot.approved_requirements_version == snapshot.requirements_version
}

fn plan_approved(snapshot: &WorkflowSnapshot) -> bool {
    requirements_approved(snapshot)
        && snapshot.plan_version.is_some()
        && snapshot.approved_plan_version == snapshot.plan_version
        && snapshot.approved_permissions_version == snapshot.plan_version
}

pub(crate) fn validate_snapshot(snapshot: &WorkflowSnapshot) -> Result<(), WorkflowError> {
    snapshot.id.validate()?;
    for (current, approval) in [
        (
            snapshot.requirements_version,
            snapshot.approved_requirements_version,
        ),
        (snapshot.plan_version, snapshot.approved_plan_version),
        (snapshot.plan_version, snapshot.approved_permissions_version),
        (snapshot.result_version, snapshot.accepted_result_version),
    ] {
        if current == Some(0) || approval.is_some() && approval != current {
            return Err(WorkflowError::StaleVersion(
                "invalid or stale approval".into(),
            ));
        }
    }
    if snapshot.result_version == Some(0)
        || (snapshot.approved_plan_version.is_some()
            || snapshot.approved_permissions_version.is_some())
            && !requirements_approved(snapshot)
        || snapshot.accepted_result_version.is_some() && !plan_approved(snapshot)
        || snapshot.stage == WorkflowStage::Blocked
            && snapshot
                .blocked_reason
                .as_deref()
                .is_none_or(|reason| reason.trim().is_empty())
    {
        return Err(WorkflowError::InvalidState(
            "approval dependencies or blocked reason are missing".into(),
        ));
    }
    if matches!(
        snapshot.stage,
        WorkflowStage::Designing | WorkflowStage::TaskReview
    ) && !requirements_approved(snapshot)
        || matches!(
            snapshot.stage,
            WorkflowStage::Queued
                | WorkflowStage::Executing
                | WorkflowStage::Verifying
                | WorkflowStage::AcceptanceReview
                | WorkflowStage::Accepted
        ) && !plan_approved(snapshot)
        || snapshot.stage == WorkflowStage::Accepted
            && (snapshot.result_version.is_none()
                || snapshot.accepted_result_version != snapshot.result_version)
    {
        return Err(WorkflowError::InvalidState(
            "stage lacks required approvals".into(),
        ));
    }
    if snapshot.stage == WorkflowStage::SpecReview && snapshot.requirements_version.is_none()
        || snapshot.stage == WorkflowStage::TaskReview && snapshot.plan_version.is_none()
        || snapshot.stage == WorkflowStage::AcceptanceReview && snapshot.result_version.is_none()
        || snapshot.stage != WorkflowStage::Blocked && snapshot.blocked_reason.is_some()
    {
        return Err(WorkflowError::InvalidState(
            "stage lacks its review artifact or has a stale blocking reason".into(),
        ));
    }
    if snapshot.plan_version.is_some() && snapshot.requirements_version.is_none()
        || snapshot.result_version.is_some() && snapshot.plan_version.is_none()
        || matches!(
            snapshot.stage,
            WorkflowStage::Intake | WorkflowStage::Clarifying
        ) && snapshot.requirements_version.is_some()
        || snapshot.stage == WorkflowStage::SpecReview
            && snapshot.approved_requirements_version.is_some()
        || snapshot.stage == WorkflowStage::TaskReview && plan_approved(snapshot)
        || snapshot.stage == WorkflowStage::AcceptanceReview
            && snapshot.accepted_result_version.is_some()
    {
        return Err(WorkflowError::InvalidState(
            "artifact dependencies or gate approvals are inconsistent".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g1(state: &mut WorkflowState) {
        state.revise_requirements().unwrap();
        state
            .review(&WorkflowCommand::ReviewRequirements {
                workflow_id: state.snapshot.id.clone(),
                version: state.snapshot.requirements_version.unwrap(),
                decision: ReviewDecision::Approve,
            })
            .unwrap();
    }

    #[test]
    fn plan_requires_g1_and_both_g2_decisions() {
        let mut state = WorkflowState::new(WorkflowId("mock".into())).unwrap();
        assert!(state.revise_plan().is_err());
        g1(&mut state);
        state.revise_plan().unwrap();
        state
            .review(&WorkflowCommand::ReviewPlan {
                workflow_id: WorkflowId("mock".into()),
                version: 1,
                plan: ReviewDecision::Approve,
                permissions: ReviewDecision::Reject,
            })
            .unwrap();
        assert_eq!(state.snapshot.stage, WorkflowStage::TaskReview);
        assert_eq!(state.snapshot.approved_permissions_version, None);
    }

    #[test]
    fn stale_or_out_of_gate_review_does_not_mutate_state() {
        let mut state = WorkflowState::new(WorkflowId("mock".into())).unwrap();
        g1(&mut state);
        let before = state.snapshot.clone();
        for version in [1, 2] {
            assert!(state
                .review(&WorkflowCommand::ReviewRequirements {
                    workflow_id: WorkflowId("mock".into()),
                    version,
                    decision: ReviewDecision::Approve,
                })
                .is_err());
            assert_eq!(state.snapshot, before);
        }
        let mut illegal = before;
        illegal.stage = WorkflowStage::Executing;
        assert!(WorkflowState::restore(illegal).is_err());
    }

    #[test]
    fn revision_invalidates_downstream_approvals() {
        let mut state = WorkflowState::new(WorkflowId("mock".into())).unwrap();
        g1(&mut state);
        state.revise_plan().unwrap();
        state
            .review(&WorkflowCommand::ReviewPlan {
                workflow_id: WorkflowId("mock".into()),
                version: 1,
                plan: ReviewDecision::Approve,
                permissions: ReviewDecision::Approve,
            })
            .unwrap();
        assert_eq!(state.snapshot.stage, WorkflowStage::Queued);
        state.revise_requirements().unwrap();
        assert_eq!(state.snapshot.approved_requirements_version, None);
        assert_eq!(state.snapshot.approved_plan_version, None);
        assert_eq!(state.snapshot.approved_permissions_version, None);
        assert_eq!(state.snapshot.stage, WorkflowStage::SpecReview);
    }

    fn queued() -> WorkflowState {
        let mut state = WorkflowState::new(WorkflowId("mock".into())).unwrap();
        g1(&mut state);
        state.revise_plan().unwrap();
        state
            .review(&WorkflowCommand::ReviewPlan {
                workflow_id: WorkflowId("mock".into()),
                version: 1,
                plan: ReviewDecision::Approve,
                permissions: ReviewDecision::Approve,
            })
            .unwrap();
        state
    }

    fn mock_ready() -> PreflightReport {
        PreflightReport {
            resources: vec![crate::workflow::ResourceCheck {
                resource: "mock".into(),
                available: true,
                detail: None,
            }],
            isolation: IsolationAssessment::Enforced {
                evidence: "mock only, NOT OS isolation".into(),
            },
        }
    }

    #[test]
    fn illegal_transitions_and_missing_preflight_do_not_execute() {
        let mut state = queued();
        let before = state.snapshot.clone();
        for stage in [
            WorkflowStage::Executing,
            WorkflowStage::Verifying,
            WorkflowStage::Accepted,
        ] {
            assert!(state.transition(stage).is_err());
            assert_eq!(state.snapshot, before);
        }
        let mut report = mock_ready();
        report.resources[0].available = false;
        assert!(matches!(
            state.start_execution(&report),
            Err(WorkflowError::Blocked(_))
        ));
        assert_eq!(state.snapshot.stage, WorkflowStage::Blocked);
        assert!(state
            .snapshot
            .blocked_reason
            .as_ref()
            .unwrap()
            .contains("mock"));
        for isolation in [
            IsolationAssessment::Unverified,
            IsolationAssessment::Blocked {
                reason: "T1 blocked".into(),
            },
            IsolationAssessment::Enforced {
                evidence: "".into(),
            },
        ] {
            let mut state = queued();
            let mut report = mock_ready();
            report.isolation = isolation;
            assert!(state.start_execution(&report).is_err());
            assert_eq!(state.snapshot.stage, WorkflowStage::Blocked);
        }
        let mut state = queued();
        let mut report = mock_ready();
        report.resources.clear();
        assert!(state.start_execution(&report).is_err());
    }

    #[test]
    fn g3_needs_actual_result_stage_and_only_user_accepts() {
        let mut state = queued();
        assert!(state.publish_result().is_err());
        state.start_execution(&mock_ready()).unwrap();
        assert!(state.revise_requirements().is_err());
        state.transition(WorkflowStage::Verifying).unwrap();
        assert!(state.revise_plan().is_err());
        state.publish_result().unwrap();
        assert_eq!(state.snapshot.stage, WorkflowStage::AcceptanceReview);
        for (version, decision, valid) in [
            (2, ReviewDecision::Approve, false),
            (1, ReviewDecision::Reject, true),
            (1, ReviewDecision::Approve, true),
        ] {
            assert_eq!(
                state
                    .review(&WorkflowCommand::ReviewResult {
                        workflow_id: WorkflowId("mock".into()),
                        version,
                        decision
                    })
                    .is_ok(),
                valid
            );
        }
        assert_eq!(state.snapshot.stage, WorkflowStage::Accepted);
        assert_eq!(state.snapshot.accepted_result_version, Some(1));
        assert!(state.cancel().is_err());
        assert!(state.revise_plan().is_err());
    }

    #[test]
    fn recovery_never_replays_unknown_effects_and_cancel_is_terminal() {
        let mut state = queued();
        state.start_execution(&mock_ready()).unwrap();
        for stage in [WorkflowStage::Executing, WorkflowStage::Verifying] {
            let mut snapshot = state.snapshot.clone();
            snapshot.stage = stage;
            let recovered = WorkflowState::recover(snapshot).unwrap();
            assert_eq!(recovered.snapshot.stage, WorkflowStage::Blocked);
            assert!(recovered
                .snapshot
                .blocked_reason
                .unwrap()
                .contains("automatic replay forbidden"));
        }
        state.cancel().unwrap();
        assert_eq!(state.snapshot.stage, WorkflowStage::Cancelled);
        assert!(state.start_execution(&mock_ready()).is_err());
        assert!(state.revise_requirements().is_err());
        assert!(state.block("retry").is_err());
    }

    #[test]
    fn overflow_and_whitespace_reason_are_not_silently_accepted() {
        let mut state = WorkflowState::new(WorkflowId("mock".into())).unwrap();
        state.revise_requirements().unwrap();
        state.snapshot.requirements_version = Some(u64::MAX);
        let before = state.snapshot.clone();
        assert!(state.revise_requirements().is_err());
        assert_eq!(state.snapshot, before);
        state.snapshot.stage = WorkflowStage::Blocked;
        state.snapshot.blocked_reason = Some("  ".into());
        assert!(WorkflowState::restore(state.snapshot).is_err());
    }
}
