//! Local review UI. All actions go to WorkflowApi, never ClientMsg/Hub.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Tabs};
use ratatui::Frame;

use super::{paint, tasks, UiState};
use crate::workflow::{
    ReviewDecision, WorkflowApi, WorkflowCommand, WorkflowError, WorkflowId, WorkflowRecord,
    WorkflowStage, WorkflowSummary,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum TaskSubview {
    #[default]
    HubJobs,
    LocalWorkflows,
}

#[derive(Clone)]
enum Action {
    Switch(TaskSubview),
    Select(WorkflowId),
    Decision(bool, ReviewDecision),
    Submit,
}

struct ReviewForm {
    id: WorkflowId,
    stage: WorkflowStage,
    version: u64,
    plan: Option<ReviewDecision>,
    permissions: Option<ReviewDecision>,
}

pub(super) struct WorkflowView {
    pub(super) subview: TaskSubview,
    pub(super) records: Vec<WorkflowSummary>,
    pub(super) detail: Option<WorkflowRecord>,
    api: Box<dyn WorkflowApi>,
    form: Option<ReviewForm>,
    hits: Vec<(Rect, Action)>,
    offset: usize,
    detail_scroll: usize,
    list: Rect,
    detail_area: Rect,
    list_max: usize,
    detail_max: usize,
}

impl Default for WorkflowView {
    fn default() -> Self {
        Self::with_api(crate::workflow::engine::in_memory_api())
    }
}

impl WorkflowView {
    pub(super) fn with_api(api: Box<dyn WorkflowApi>) -> Self {
        Self {
            subview: TaskSubview::HubJobs,
            records: Vec::new(),
            detail: None,
            api,
            form: None,
            hits: Vec::new(),
            offset: 0,
            detail_scroll: 0,
            list: Rect::default(),
            detail_area: Rect::default(),
            list_max: 0,
            detail_max: 0,
        }
    }

    fn refresh(&mut self) -> Result<(), WorkflowError> {
        self.records = self.api.list()?;
        if let Some(id) = self
            .detail
            .as_ref()
            .map(|record| record.snapshot.id.clone())
        {
            self.detail = None;
            self.detail = Some(self.api.inspect(&id)?);
        }
        Ok(())
    }

    fn select(&mut self, id: &WorkflowId) -> Result<(), WorkflowError> {
        self.detail = None;
        self.form = None;
        self.detail_scroll = 0;
        self.detail = Some(self.api.inspect(id)?);
        Ok(())
    }

    fn open_review(&mut self, version: u64) -> Result<(), WorkflowError> {
        let id = self
            .detail
            .as_ref()
            .ok_or_else(|| WorkflowError::InvalidState("先选择本地 workflow".into()))?
            .snapshot
            .id
            .clone();
        self.select(&id)?;
        let snapshot = &self
            .detail
            .as_ref()
            .ok_or_else(|| WorkflowError::NotFound(id.clone()))?
            .snapshot;
        let current = match snapshot.stage {
            WorkflowStage::SpecReview => snapshot.requirements_version,
            WorkflowStage::TaskReview => snapshot.plan_version,
            WorkflowStage::AcceptanceReview => snapshot.result_version,
            _ => {
                return Err(WorkflowError::InvalidState(
                    "当前不在 G1/G2/G3 审核关口".into(),
                ))
            }
        };
        if current != Some(version) {
            return Err(WorkflowError::StaleVersion("审核版本已过期".into()));
        }
        self.form = Some(ReviewForm {
            id,
            stage: snapshot.stage,
            version,
            plan: None,
            permissions: None,
        });
        Ok(())
    }

    fn submit_review(&mut self) -> Result<(), WorkflowError> {
        let form = self
            .form
            .as_ref()
            .ok_or_else(|| WorkflowError::InvalidState("没有打开审核表单".into()))?;
        let decision = form
            .plan
            .ok_or_else(|| WorkflowError::InvalidState("须选择批准或拒绝".into()))?;
        let command = match form.stage {
            WorkflowStage::SpecReview => WorkflowCommand::ReviewRequirements {
                workflow_id: form.id.clone(),
                version: form.version,
                decision,
            },
            WorkflowStage::TaskReview => WorkflowCommand::ReviewPlan {
                workflow_id: form.id.clone(),
                version: form.version,
                plan: decision,
                permissions: form
                    .permissions
                    .ok_or_else(|| WorkflowError::InvalidState("计划与权限须分别决定".into()))?,
            },
            WorkflowStage::AcceptanceReview => WorkflowCommand::ReviewResult {
                workflow_id: form.id.clone(),
                version: form.version,
                decision,
            },
            _ => return Err(WorkflowError::InvalidState("非法审核关口".into())),
        };
        let snapshot = self.api.dispatch(command)?;
        self.form = None;
        self.select(&snapshot.id)?;
        self.refresh()
    }
}

pub(super) fn route(ui: &mut UiState, args: &str) {
    tasks::set_page(ui, tasks::Page::Tasks);
    let view = &mut ui.tasks.workflow;
    view.subview = TaskSubview::LocalWorkflows;
    let result = (|| {
        let args = args.trim();
        if let Some(version) = args.strip_prefix("approve ") {
            let version = version
                .parse::<u64>()
                .map_err(|_| WorkflowError::InvalidState("用法 /workflow approve <版本>".into()))?;
            view.open_review(version)?;
        } else if let Some(id) = args.strip_prefix("show ") {
            view.select(&WorkflowId(id.trim().into()))?;
        } else if args == "cancel" {
            let id = view
                .detail
                .as_ref()
                .ok_or_else(|| WorkflowError::InvalidState("先选择 workflow".into()))?
                .snapshot
                .id
                .clone();
            view.api.dispatch(WorkflowCommand::Cancel {
                workflow_id: id.clone(),
            })?;
            view.select(&id)?;
        } else if !args.is_empty() && args != "list" {
            if args == "approve" {
                return Err(WorkflowError::InvalidState(
                    "用法 /workflow approve <版本>".into(),
                ));
            }
            let snapshot = view.api.dispatch(WorkflowCommand::StartDraft {
                request: args.into(),
                workspace: std::env::current_dir()
                    .map_err(|error| WorkflowError::Unavailable(error.to_string()))?,
            })?;
            view.select(&snapshot.id)?;
        }
        view.refresh()
    })();
    ui.toast = match result {
        Ok(()) => "本地 workflow · 本会话内存账本（未授权磁盘保存）；审核不会自动执行".into(),
        Err(error) => format!("本地 workflow：{error:?}"),
    };
}

pub(super) fn tabs(frame: &mut Frame, ui: &mut UiState, area: Rect) -> Rect {
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    let view = &mut ui.tasks.workflow;
    view.hits.clear();
    frame.render_widget(
        Tabs::new(["Hub Jobs", "Local workflows"])
            .select(usize::from(view.subview == TaskSubview::LocalWorkflows))
            .style(ratatui::style::Style::default().fg(ui.palette.dim))
            .highlight_style(ratatui::style::Style::default().fg(ui.palette.accent)),
        parts[0],
    );
    for (x, width, subview) in [
        (0, 11, TaskSubview::HubJobs),
        (12, 19, TaskSubview::LocalWorkflows),
    ] {
        view.hits.push((
            Rect {
                x: area.x + x.min(area.width),
                y: area.y,
                width: width.min(area.width.saturating_sub(x)),
                height: parts[0].height,
            },
            Action::Switch(subview),
        ));
    }
    parts[1]
}

fn gate(stage: WorkflowStage) -> &'static str {
    match stage {
        WorkflowStage::SpecReview => "G1 需求审核",
        WorkflowStage::TaskReview => "G2 计划 / 权限审核",
        WorkflowStage::AcceptanceReview => "G3 产物验收",
        WorkflowStage::Blocked => "blocked",
        _ => "本地 workflow",
    }
}

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    let view = &mut ui.tasks.workflow;
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(38),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(area);
    view.list = columns[0];
    view.list_max = view
        .records
        .len()
        .saturating_sub(columns[0].height as usize);
    view.offset = view.offset.min(view.list_max);
    let mut lines = Vec::new();
    for (index, record) in view
        .records
        .iter()
        .skip(view.offset)
        .take(columns[0].height as usize)
        .enumerate()
    {
        lines.push(Line::raw(format!(
            "{} {}",
            gate(record.stage),
            record.title
        )));
        view.hits.push((
            Rect {
                y: columns[0].y + index as u16,
                height: 1,
                ..columns[0]
            },
            Action::Select(record.id.clone()),
        ));
    }
    frame.render_widget(Paragraph::new(lines), columns[0]);
    paint::scrollbar(
        frame,
        columns[0],
        view.records.len(),
        view.offset,
        &ui.palette,
    );
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(3)])
        .split(columns[2]);
    view.detail_area = parts[0];
    let mut detail = vec!["本会话内存账本 · 不经 Hub · 真隔离执行 blocked".into()];
    if let Some(record) = &view.detail {
        detail.push(format!(
            "{} · {}",
            record.snapshot.id.0,
            gate(record.snapshot.stage)
        ));
        detail.push(format!(
            "需求 {:?} / 批准 {:?}; 计划 {:?} / 批准 {:?}; 权限 {:?}; 产物 {:?} / 验收 {:?}",
            record.snapshot.requirements_version,
            record.snapshot.approved_requirements_version,
            record.snapshot.plan_version,
            record.snapshot.approved_plan_version,
            record.snapshot.approved_permissions_version,
            record.snapshot.result_version,
            record.snapshot.accepted_result_version
        ));
        for (title, artifact) in [
            ("需求", &record.requirements),
            ("计划（含权限）", &record.plan),
            ("执行证据 / 产物", &record.result),
        ] {
            if let Some(artifact) = artifact {
                detail.push(title.into());
                detail.push(
                    serde_json::to_string_pretty(artifact)
                        .unwrap_or_else(|error| format!("产物不可呈现：{error}")),
                );
            }
        }
        if let Some(reason) = &record.snapshot.blocked_reason {
            detail.push(format!("blocked: {reason}"));
        }
    } else {
        detail
            .push("/workflow <需求> 建立草稿；选择后 /workflow approve <版本> 打开审核表单".into());
    }
    let lines: Vec<_> = detail
        .iter()
        .flat_map(|text| text.lines())
        .flat_map(|text| {
            paint::wrap_spans(
                vec![Span::raw(text.to_string())],
                parts[0].width.saturating_sub(1).max(1) as usize,
            )
        })
        .map(Line::from)
        .collect();
    view.detail_max = lines.len().saturating_sub(parts[0].height as usize);
    view.detail_scroll = view.detail_scroll.min(view.detail_max);
    paint::scrollbar(
        frame,
        parts[0],
        lines.len(),
        view.detail_scroll,
        &ui.palette,
    );
    frame.render_widget(
        Paragraph::new(
            lines
                .into_iter()
                .skip(view.detail_scroll)
                .collect::<Vec<_>>(),
        ),
        parts[0],
    );
    if let Some(form) = &view.form {
        for (row, permission, label) in [(0, false, "批准/拒绝"), (1, true, "权限批准/拒绝")]
        {
            if permission && form.stage != WorkflowStage::TaskReview {
                continue;
            }
            let y = parts[1].y + row;
            if y >= parts[1].bottom() {
                continue;
            }
            let choice = if permission {
                form.permissions
            } else {
                form.plan
            };
            let approve = Rect {
                y,
                height: 1,
                width: parts[1].width / 2,
                ..parts[1]
            };
            let reject = Rect {
                x: parts[1].x + parts[1].width / 2,
                y,
                height: 1,
                width: parts[1].width - parts[1].width / 2,
            };
            frame.render_widget(
                Paragraph::new(format!(
                    "{label} [批准] {}",
                    if choice == Some(ReviewDecision::Approve) {
                        "*"
                    } else {
                        ""
                    }
                )),
                approve,
            );
            frame.render_widget(
                Paragraph::new(format!(
                    "[拒绝] {}",
                    if choice == Some(ReviewDecision::Reject) {
                        "*"
                    } else {
                        ""
                    }
                )),
                reject,
            );
            view.hits.push((
                approve,
                Action::Decision(permission, ReviewDecision::Approve),
            ));
            view.hits
                .push((reject, Action::Decision(permission, ReviewDecision::Reject)));
        }
        if parts[1].height >= 3 {
            let submit = Rect {
                y: parts[1].y + 2,
                height: 1,
                ..parts[1]
            };
            frame.render_widget(Paragraph::new("[提交本版本审核决定]"), submit);
            view.hits.push((submit, Action::Submit));
        }
    }
}

pub(super) fn click(ui: &mut UiState, x: u16, y: u16) -> bool {
    let view = &mut ui.tasks.workflow;
    let Some(action) = view
        .hits
        .iter()
        .find(|(rect, _)| rect.contains((x, y).into()))
        .map(|(_, action)| action.clone())
    else {
        return view.subview == TaskSubview::LocalWorkflows;
    };
    let result = match action {
        Action::Switch(subview) => {
            view.subview = subview;
            if subview == TaskSubview::LocalWorkflows {
                view.refresh()
            } else {
                Ok(())
            }
        }
        Action::Select(id) => view.select(&id),
        Action::Decision(permission, decision) => match view.form.as_mut() {
            Some(form) => {
                if permission {
                    form.permissions = Some(decision);
                } else {
                    form.plan = Some(decision);
                }
                Ok(())
            }
            None => Err(WorkflowError::InvalidState("没有审核表单".into())),
        },
        Action::Submit => view.submit_review(),
    };
    ui.toast = match result {
        Ok(()) => "本地审核状态已更新；无 Hub 消息或自动执行".into(),
        Err(error) => format!("本地审核失败：{error:?}"),
    };
    true
}

pub(super) fn scroll(view: &mut WorkflowView, x: u16, y: u16, up: bool, amount: usize) {
    let (offset, max) = if view.detail_area.contains((x, y).into()) {
        (&mut view.detail_scroll, view.detail_max)
    } else {
        (&mut view.offset, view.list_max)
    };
    *offset = if up {
        offset.saturating_sub(amount)
    } else {
        offset.saturating_add(amount).min(max)
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{model::WorkflowState, testing::FakeWorkflowApi, WorkflowSnapshot};
    use ratatui::{backend::TestBackend, Terminal};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};

    struct Shared(Rc<RefCell<FakeWorkflowApi>>);
    impl WorkflowApi for Shared {
        fn list(&mut self) -> Result<Vec<WorkflowSummary>, WorkflowError> {
            self.0.borrow_mut().list()
        }
        fn load(&mut self, id: &WorkflowId) -> Result<WorkflowSnapshot, WorkflowError> {
            self.0.borrow_mut().load(id)
        }
        fn inspect(&mut self, id: &WorkflowId) -> Result<WorkflowRecord, WorkflowError> {
            self.0.borrow_mut().inspect(id)
        }
        fn dispatch(
            &mut self,
            command: WorkflowCommand,
        ) -> Result<WorkflowSnapshot, WorkflowError> {
            self.0.borrow_mut().dispatch(command)
        }
    }

    fn fixture(stage: WorkflowStage) -> (UiState, Rc<RefCell<FakeWorkflowApi>>, WorkflowState) {
        let id = WorkflowId("ui-mock".into());
        let mut state = WorkflowState::new(id.clone()).unwrap();
        state.revise_requirements().unwrap();
        if stage != WorkflowStage::SpecReview {
            state
                .review(&WorkflowCommand::ReviewRequirements {
                    workflow_id: id.clone(),
                    version: 1,
                    decision: ReviewDecision::Approve,
                })
                .unwrap();
            state.revise_plan().unwrap();
        }
        if stage == WorkflowStage::AcceptanceReview {
            state
                .review(&WorkflowCommand::ReviewPlan {
                    workflow_id: id.clone(),
                    version: 1,
                    plan: ReviewDecision::Approve,
                    permissions: ReviewDecision::Approve,
                })
                .unwrap();
            state
                .start_execution(&crate::workflow::PreflightReport {
                    resources: vec![crate::workflow::ResourceCheck {
                        resource: "mock".into(),
                        available: true,
                        detail: None,
                    }],
                    isolation: crate::workflow::IsolationAssessment::Enforced {
                        evidence: "mock only".into(),
                    },
                })
                .unwrap();
            state.transition(WorkflowStage::Verifying).unwrap();
            state.publish_result().unwrap();
        }
        let record = WorkflowRecord {
            summary: WorkflowSummary {
                id: id.clone(),
                stage,
                title: "fake review".into(),
                updated_at: 1,
            },
            snapshot: state.snapshot().clone(),
            requirements: Some(json!({"scope":"mock-scope","acceptance":"mock-check"})),
            plan: (stage != WorkflowStage::SpecReview)
                .then(|| json!({"tasks":[],"permissions":"mock-permissions"})),
            result: (stage == WorkflowStage::AcceptanceReview)
                .then(|| json!({"evidence":"mock-evidence","not_real_execution":true})),
        };
        let mut api = FakeWorkflowApi::default();
        api.records.insert(id.clone(), record.clone());
        api.summaries.push(record.summary);
        api.snapshots.insert(id, state.snapshot().clone());
        let shared = Rc::new(RefCell::new(api));
        let mut ui = super::super::tests::sample();
        ui.tasks.workflow = WorkflowView::with_api(Box::new(Shared(shared.clone())));
        (ui, shared, state)
    }

    fn render(ui: &mut UiState) -> String {
        let mut terminal = Terminal::new(TestBackend::new(160, 32)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, ui))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn press(ui: &mut UiState, predicate: impl Fn(&Action) -> bool) {
        render(ui);
        let rect = ui
            .tasks
            .workflow
            .hits
            .iter()
            .find(|(_, action)| predicate(action))
            .unwrap()
            .0;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        assert!(tasks::click(ui, Some(&tx), rect.x, rect.y));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn g1_g2_g3_artifacts_render_and_approve_command_only_opens_form() {
        for (stage, label, artifact) in [
            (WorkflowStage::SpecReview, "G1", "mock-scope"),
            (WorkflowStage::TaskReview, "G2", "mock-permissions"),
            (WorkflowStage::AcceptanceReview, "G3", "mock-evidence"),
        ] {
            let (mut ui, api, _) = fixture(stage);
            ui.input = "private current draft".into();
            route(&mut ui, "show ui-mock");
            route(&mut ui, "approve 1");
            assert!(api.borrow().commands.is_empty());
            let text = render(&mut ui);
            assert!(text.contains(label) && text.contains(artifact), "{text}");
            assert!(text.contains("Hub Jobs") && text.contains("Local workflows"));
            assert_eq!(ui.input, "private current draft");
            route(&mut ui, "approve 2");
            assert!(ui.toast.contains("StaleVersion"));
            assert!(api.borrow().commands.is_empty());
        }
    }

    #[test]
    fn g2_decisions_are_independent_and_never_send_hub_messages() {
        let (mut ui, api, mut state) = fixture(WorkflowStage::TaskReview);
        route(&mut ui, "show ui-mock");
        route(&mut ui, "approve 1");
        press(&mut ui, |action| {
            matches!(action, Action::Decision(false, ReviewDecision::Approve))
        });
        press(&mut ui, |action| matches!(action, Action::Submit));
        assert!(api.borrow().commands.is_empty());
        assert!(ui.toast.contains("分别决定"));
        press(&mut ui, |action| {
            matches!(action, Action::Decision(true, ReviewDecision::Reject))
        });
        let command = WorkflowCommand::ReviewPlan {
            workflow_id: WorkflowId("ui-mock".into()),
            version: 1,
            plan: ReviewDecision::Approve,
            permissions: ReviewDecision::Reject,
        };
        state.review(&command).unwrap();
        api.borrow_mut()
            .enqueue_response(Ok(state.snapshot().clone()));
        press(&mut ui, |action| matches!(action, Action::Submit));
        assert_eq!(api.borrow().commands, vec![command]);
        assert_eq!(
            ui.tasks.workflow.detail.as_ref().unwrap().snapshot.stage,
            WorkflowStage::TaskReview
        );
        press(&mut ui, |action| {
            matches!(action, Action::Switch(TaskSubview::HubJobs))
        });
        assert_eq!(ui.tasks.workflow.subview, TaskSubview::HubJobs);
    }

    #[test]
    fn failed_or_stale_review_is_visible_and_does_not_fake_success() {
        let (mut ui, api, _) = fixture(WorkflowStage::SpecReview);
        route(&mut ui, "show ui-mock");
        route(&mut ui, "approve 1");
        api.borrow_mut()
            .enqueue_response(Err(WorkflowError::StaleVersion(
                "changed outside this view".into(),
            )));
        press(&mut ui, |action| {
            matches!(action, Action::Decision(false, ReviewDecision::Approve))
        });
        press(&mut ui, |action| matches!(action, Action::Submit));
        assert!(ui.toast.contains("StaleVersion"));
        assert_eq!(
            ui.tasks.workflow.detail.as_ref().unwrap().snapshot.stage,
            WorkflowStage::SpecReview
        );
        assert_eq!(api.borrow().commands.len(), 1);
        route(&mut ui, "show missing");
        assert!(ui.toast.contains("NotFound"));
        assert!(ui.tasks.workflow.detail.is_none());
    }

    #[test]
    fn memory_draft_and_local_scroll_preserve_hub_lifecycle_and_current_draft() {
        let mut ui = super::super::tests::sample();
        ui.input = "current draft".into();
        ui.scroll = 7;
        route(&mut ui, "local request");
        assert_eq!(ui.tasks.workflow.records.len(), 1);
        assert_eq!(
            ui.tasks.workflow.detail.as_ref().unwrap().snapshot.stage,
            WorkflowStage::SpecReview
        );
        let id = ui
            .tasks
            .workflow
            .detail
            .as_ref()
            .unwrap()
            .snapshot
            .id
            .clone();
        let mut artifact = ui
            .tasks
            .workflow
            .detail
            .as_ref()
            .unwrap()
            .requirements
            .clone()
            .unwrap();
        artifact["notes"] = json!("long mock detail ".repeat(200));
        ui.tasks
            .workflow
            .api
            .dispatch(WorkflowCommand::ReviseRequirements {
                workflow_id: id.clone(),
                content: artifact,
            })
            .unwrap();
        route(&mut ui, &format!("show {}", id.0));
        render(&mut ui);
        let detail = ui.tasks.workflow.detail_area;
        tasks::wheel(
            &mut ui,
            detail.x,
            detail.y,
            crossterm::event::MouseEventKind::ScrollDown,
        );
        assert!(ui.tasks.workflow.detail_scroll > 0);
        assert_eq!(ui.tasks.workflow.offset, 0);
        assert_eq!(ui.scroll, 7);
        assert_eq!(ui.input, "current draft");
        route(&mut ui, "cancel");
        assert_eq!(
            ui.tasks.workflow.detail.as_ref().unwrap().snapshot.stage,
            WorkflowStage::Cancelled
        );
    }

    #[test]
    fn review_subview_handles_small_terminals_without_panics() {
        for stage in [
            WorkflowStage::SpecReview,
            WorkflowStage::TaskReview,
            WorkflowStage::AcceptanceReview,
        ] {
            let (mut ui, _, _) = fixture(stage);
            route(&mut ui, "show ui-mock");
            route(&mut ui, "approve 1");
            for (width, height) in [(12, 4), (30, 8), (80, 20)] {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
            }
        }
    }
}
