package core

import (
	"database/sql"
	"errors"
	"fmt"
	"strings"

	"github.com/google/uuid"
)

func (s *QAStore) SetProject(project string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.project = project
}

func (s *QAStore) Project() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.project
}

func (s *QAStore) ReceiptCursor() (int64, error) {
	var cursor int64
	err := s.transaction(func(tx *sql.Tx) error {
		return tx.QueryRow("SELECT coalesce(max(rowid),0) FROM qa_receipts").Scan(&cursor)
	})
	return cursor, err
}

func qaDiscoveryReceipt(r QAReceipt) bool {
	return knowledgeName(r.Project) && r.PlanID == "" && r.CaseID == "" &&
		(r.Status == "success" || r.Status == "error" || r.Status == "rejected") && len(r.SHA256) == 64 &&
		!strings.HasPrefix(r.Tool, "knowledge_") && !strings.HasPrefix(r.Tool, "skill_") &&
		!strings.HasPrefix(r.Tool, "context_") && !strings.HasPrefix(r.Tool, "qa_")
}

func qaExecutionReceipt(r QAReceipt) bool {
	return r.PlanID != "" && r.CaseID != "" && r.Attempt > 0 &&
		(r.Status == "success" || r.Status == "error" || r.Status == "rejected") && len(r.SHA256) == 64 &&
		!strings.HasPrefix(r.Tool, "knowledge_") && !strings.HasPrefix(r.Tool, "skill_") &&
		!strings.HasPrefix(r.Tool, "context_") && !strings.HasPrefix(r.Tool, "qa_")
}

func qaReceiptKind(r QAReceipt) string {
	if r.Status == "error" || r.Status == "rejected" {
		return "error"
	}
	return ""
}

func qaCaptureExecution(tx *sql.Tx, receipts []QAReceipt) error {
	existing, err := qaLoad[QACandidate](tx, "SELECT payload FROM qa_candidates")
	if err != nil {
		return err
	}
	covered := map[string]bool{}
	for _, c := range existing {
		for _, id := range c.Evidence {
			covered[id] = true
		}
	}
	for _, r := range receipts {
		if !qaExecutionReceipt(r) || covered[r.ID] {
			continue
		}
		plans, err := qaLoad[QAPlan](tx, "SELECT payload FROM qa_plans WHERE id=?", r.PlanID)
		if err != nil {
			return err
		}
		if len(plans) != 1 || !knowledgeName(plans[0].Project) {
			return fmt.Errorf("execution evidence references an unknown or invalid plan %q", r.PlanID)
		}
		if r.Project != "" && r.Project != plans[0].Project {
			if err := qaEvent(tx, "execution_evidence_scope_conflict", r); err != nil {
				return err
			}
			continue
		}
		if _, err := qaCase(tx, r.PlanID, r.CaseID); err != nil {
			return fmt.Errorf("execution evidence case: %w", err)
		}
		index := -1
		for i := range existing {
			c := &existing[i]
			if c.Origin == "execution" && c.NeedsCuration && c.State == "proposed" &&
				c.PlanID == r.PlanID && c.CaseID == r.CaseID && c.Attempt == r.Attempt &&
				c.Kind == qaReceiptKind(r) && len(c.Evidence) < 20 {
				index = i
				break
			}
		}
		if index < 0 {
			existing = append(existing, QACandidate{
				ID: uuid.NewString(), Project: plans[0].Project, Origin: "execution",
				Kind:   qaReceiptKind(r),
				PlanID: r.PlanID, CaseID: r.CaseID, Attempt: r.Attempt,
				NeedsCuration: true, State: "proposed", CreatedAt: qaNow(),
				Title:       "待提炼的用例执行记录",
				Phenomenon:  "宿主保存了实际用例工具回执索引；尚未提炼或核验页面事实、操作步骤及版本。",
				Limitations: "工具执行成功不等于业务通过；失败回执不证明产品缺陷。须复查原始消息或报告，用 qa_candidate 补全后才能核准。",
			})
			index = len(existing) - 1
			if existing[index].Kind == "error" {
				existing[index].Title = "待提炼的用例错误"
				existing[index].Phenomenon = "宿主保留了错误或拒发回执索引；须查原始消息以确认现象、条件与处置结果。"
				existing[index].Limitations = "拒发表示未调用工具；错误不等于产品缺陷或已解决。未知副作用不得重放，核验后才能发布。"
			}
		}
		c := &existing[index]
		c.Evidence = append(c.Evidence, r.ID)
		covered[r.ID] = true
		if err := qaPut(tx, "qa_candidates", c.ID, *c); err != nil {
			return err
		}
		if err := qaEvent(tx, "execution_evidence_captured", *c); err != nil {
			return err
		}
	}
	return nil
}

func (s *QAStore) CaptureExecution() error {
	return s.transaction(func(tx *sql.Tx) error {
		receipts, err := qaLoad[QAReceipt](tx, `SELECT payload FROM qa_receipts
			WHERE json_extract(payload,'$.plan_id')!='' AND json_extract(payload,'$.case_id')!=''
			AND json_extract(payload,'$.status') IN ('success','error','rejected') ORDER BY rowid`)
		if err != nil {
			return err
		}
		return qaCaptureExecution(tx, receipts)
	})
}

// Capture only evidence indexes, never inferred facts or a copy of the conversation.
func (s *QAStore) CaptureExploration(after int64) error {
	return s.transaction(func(tx *sql.Tx) error {
		receipts, err := qaLoad[QAReceipt](tx, `SELECT payload FROM qa_receipts WHERE rowid>?
			AND coalesce(json_extract(payload,'$.project'),'')!=''
			AND json_extract(payload,'$.plan_id')='' AND json_extract(payload,'$.case_id')=''
			AND json_extract(payload,'$.status') IN ('success','error','rejected') ORDER BY rowid`, after)
		if err != nil {
			return err
		}
		eligible := receipts[:0]
		for _, r := range receipts {
			if qaDiscoveryReceipt(r) {
				eligible = append(eligible, r)
			}
		}
		if len(eligible) == 0 {
			return nil
		}
		existing, err := qaLoad[QACandidate](tx, "SELECT payload FROM qa_candidates")
		if err != nil {
			return err
		}
		covered := map[string]bool{}
		for _, c := range existing {
			for _, id := range c.Evidence {
				covered[id] = true
			}
		}
		type groupKey struct{ project, kind string }
		groups := map[groupKey][]string{}
		keys := []groupKey{}
		for _, r := range eligible {
			if !covered[r.ID] {
				key := groupKey{r.Project, qaReceiptKind(r)}
				if _, exists := groups[key]; !exists {
					keys = append(keys, key)
				}
				groups[key] = append(groups[key], r.ID)
			}
		}
		for _, key := range keys {
			ids := groups[key]
			for len(ids) > 0 {
				size := min(len(ids), 20)
				c := QACandidate{
					ID: uuid.NewString(), Project: key.project, Origin: "exploration", Kind: key.kind, NeedsCuration: true,
					Title: "待提炼的项目工具记录", State: "proposed", CreatedAt: qaNow(),
					Evidence:    append([]string(nil), ids[:size]...),
					Phenomenon:  "宿主保存了实际工具回执索引；尚未提炼或核验页面事实、操作步骤及版本。",
					Limitations: "工具执行成功不等于业务通过；失败回执不证明产品缺陷。须复查原始消息或报告，用 qa_discovery 补全后才能核准。",
				}
				if key.kind == "error" {
					c.Title = "待提炼的探索错误"
					c.Phenomenon = "宿主保留了错误或拒发回执索引；须查原始消息以确认现象、条件与处置结果。"
					c.Limitations = "拒发表示未调用工具；错误不等于产品缺陷或已解决。未知副作用不得重放，核验后才能发布。"
				}
				if err := qaPut(tx, "qa_candidates", c.ID, c); err != nil {
					return err
				}
				if err := qaEvent(tx, "exploration_captured", c); err != nil {
					return err
				}
				ids = ids[size:]
			}
		}
		return nil
	})
}

func (s *QAStore) CreateDiscovery(candidateID string, c QACandidate) (QACandidate, error) {
	if err := qaValidateCandidate(c); err != nil {
		return QACandidate{}, err
	}
	c.ID, c.CreatedAt, c.State = uuid.NewString(), qaNow(), "proposed"
	c.Origin, c.NeedsCuration = "exploration", false
	c.PlanID, c.CaseID, c.Expected, c.Actual, c.Attempt = "", "", "", "", 0
	c.ReviewNote, c.PublishedFile = "", ""
	err := s.transaction(func(tx *sql.Tx) error {
		if !knowledgeName(c.Project) || c.Project != s.project {
			return errors.New("exploration requires the project explicitly resolved from user context; do not guess a project")
		}
		receipts, err := qaEvidence(tx, c.Evidence)
		if err != nil {
			return err
		}
		for _, r := range receipts {
			if !qaDiscoveryReceipt(r) || r.Project != c.Project {
				return errors.New("exploration requires confirmed non-case tool receipts from the same project, not knowledge, stale cases or unknown outcomes")
			}
		}
		existing, err := qaLoad[QACandidate](tx, "SELECT payload FROM qa_candidates")
		if err != nil {
			return err
		}
		for _, old := range existing {
			if (candidateID != "" && old.ID == candidateID) ||
				(candidateID == "" && old.Project == c.Project && qaEvidenceKey(old.Evidence) == qaEvidenceKey(c.Evidence)) {
				if old.Origin != "exploration" || !old.NeedsCuration || old.State != "proposed" ||
					old.Project != c.Project || qaEvidenceKey(old.Evidence) != qaEvidenceKey(c.Evidence) {
					return errors.New("only an uncurated exploration draft with the exact same evidence can be refined")
				}
				c.ID, c.CreatedAt = old.ID, old.CreatedAt
				c.Kind = old.Kind
				candidateID = ""
				break
			}
		}
		if candidateID != "" {
			return fmt.Errorf("unknown exploration draft %q", candidateID)
		}
		return qaSaveProposal(tx, c)
	})
	return c, err
}
