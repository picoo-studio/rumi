package core

import (
	"crypto/sha256"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/google/uuid"
)

type QAPlan struct {
	ID        string `json:"id"`
	Project   string `json:"project"`
	Title     string `json:"title"`
	Source    string `json:"source"`
	CreatedAt string `json:"created_at"`
}

type QADependencyState struct {
	ID     string `json:"id"`
	Status string `json:"status"`
}

type QACase struct {
	PlanID            string              `json:"plan_id"`
	ID                string              `json:"id"`
	Title             string              `json:"title"`
	Expected          string              `json:"expected"`
	Dependencies      []string            `json:"dependencies"`
	UnmetDependencies []QADependencyState `json:"unmet_dependencies,omitempty"`
	Status            string              `json:"status"`
	Checkpoint        string              `json:"checkpoint"`
	Actual            string              `json:"actual"`
	Evidence          []string            `json:"evidence"`
	Attempt           int                 `json:"attempt"`
	StartedAt         string              `json:"started_at"`
	UpdatedAt         string              `json:"updated_at"`
	ElapsedMS         int64               `json:"elapsed_ms"`
}

type QAReceipt struct {
	ID          string `json:"id"`
	CallID      string `json:"call_id"`
	Tool        string `json:"tool"`
	Project     string `json:"project,omitempty"`
	PlanID      string `json:"plan_id"`
	CaseID      string `json:"case_id"`
	Attempt     int    `json:"attempt"`
	Status      string `json:"status"`
	StartedAt   string `json:"started_at"`
	FinishedAt  string `json:"finished_at"`
	DurationMS  int64  `json:"duration_ms"`
	SHA256      string `json:"sha256"`
	ErrorSHA256 string `json:"error_sha256,omitempty"`
}

type QACandidate struct {
	ID            string   `json:"id"`
	Project       string   `json:"project"`
	Origin        string   `json:"origin,omitempty"`
	Kind          string   `json:"kind,omitempty"`
	NeedsCuration bool     `json:"needs_curation,omitempty"`
	Title         string   `json:"title"`
	Phenomenon    string   `json:"phenomenon"`
	Hypothesis    string   `json:"hypothesis"`
	Procedure     string   `json:"procedure"`
	Applicability string   `json:"applicability"`
	Limitations   string   `json:"limitations"`
	PlanID        string   `json:"plan_id"`
	CaseID        string   `json:"case_id"`
	Evidence      []string `json:"evidence"`
	State         string   `json:"state"`
	ReviewNote    string   `json:"review_note"`
	Reviewer      string   `json:"reviewer,omitempty"`
	PublishedFile string   `json:"published_file"`
	CreatedAt     string   `json:"created_at"`
	Expected      string   `json:"expected"`
	Actual        string   `json:"actual"`
	Attempt       int      `json:"attempt"`
}

type QASource struct {
	ReceiptID string `json:"receipt_id"`
	Project   string `json:"project"`
	File      string `json:"file"`
	SHA256    string `json:"sha256"`
}

type QAUse struct {
	ID          string `json:"id"`
	PlanID      string `json:"plan_id"`
	CaseID      string `json:"case_id"`
	Attempt     int    `json:"attempt"`
	ReceiptID   string `json:"receipt_id"`
	File        string `json:"file"`
	SHA256      string `json:"sha256"`
	Reason      string `json:"reason"`
	Outcome     string `json:"outcome"`
	OutcomeNote string `json:"outcome_note"`
}

type QAMetrics struct {
	Cases              map[string]int `json:"cases"`
	Attempts           int            `json:"attempts"`
	Interruptions      int            `json:"interruptions"`
	ToolCalls          int            `json:"tool_calls"`
	ToolErrors         int            `json:"tool_errors"`
	RejectedToolCalls  int            `json:"rejected_tool_calls"`
	UncertainToolCalls int            `json:"uncertain_tool_calls"`
	ToolDurationMS     int64          `json:"tool_duration_ms"`
	Candidates         map[string]int `json:"candidates"`
	RetrievedSources   int            `json:"retrieved_sources"`
	Adoptions          int            `json:"adoptions"`
	ReportedHelped     int            `json:"reported_helped"`
	ReportedNoEffect   int            `json:"reported_no_effect"`
	ReportedBlocked    int            `json:"reported_blocked"`
}

type QAState struct {
	Plans      []QAPlan      `json:"plans"`
	Cases      []QACase      `json:"cases"`
	Candidates []QACandidate `json:"candidates"`
	Receipts   []QAReceipt   `json:"receipts"`
	Sources    []QASource    `json:"sources"`
	Uses       []QAUse       `json:"uses"`
	Metrics    QAMetrics     `json:"metrics"`
}

type QAStore struct {
	mu      sync.Mutex
	db      *sql.DB
	project string
}

const qaSchema = `
CREATE TABLE IF NOT EXISTS qa_plans(id TEXT PRIMARY KEY, payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS qa_cases(plan_id TEXT, id TEXT, payload TEXT NOT NULL, PRIMARY KEY(plan_id,id));
CREATE TABLE IF NOT EXISTS qa_receipts(id TEXT PRIMARY KEY, payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS qa_candidates(id TEXT PRIMARY KEY, payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS qa_sources(id TEXT PRIMARY KEY, payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS qa_uses(id TEXT PRIMARY KEY, payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS qa_events(id INTEGER PRIMARY KEY, kind TEXT, payload TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS qa_review_progress(project TEXT PRIMARY KEY, cursor INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS qa_case_status ON qa_cases(json_extract(payload,'$.status'));
CREATE INDEX IF NOT EXISTS qa_receipt_status ON qa_receipts(json_extract(payload,'$.status'));
`

func OpenQAStore(sessionDir string) (*QAStore, error) {
	path := filepath.Join(sessionDir, "qa.db")
	if info, err := os.Lstat(path); err == nil && !info.Mode().IsRegular() {
		return nil, errors.New("QA ledger must be a regular file, not a symlink")
	} else if err != nil && !errors.Is(err, os.ErrNotExist) {
		return nil, err
	}
	file, err := os.OpenFile(path, os.O_CREATE|os.O_RDWR, 0600)
	if err != nil {
		return nil, fmt.Errorf("open QA ledger: %w", err)
	}
	if err := file.Close(); err != nil {
		return nil, err
	}
	db, err := sql.Open("sqlite", path)
	if err != nil {
		return nil, err
	}
	db.SetMaxOpenConns(1)
	if _, err := db.Exec("PRAGMA busy_timeout=5000;" + qaSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("initialize QA ledger: %w", err)
	}
	return &QAStore{db: db}, nil
}

func (s *QAStore) Close() error { return s.db.Close() }

func qaNow() string { return time.Now().UTC().Format(time.RFC3339Nano) }

func qaText(value string, limit int) bool {
	return strings.TrimSpace(value) != "" && len(value) <= limit && !strings.ContainsRune(value, 0)
}

func qaJSON(value any) (string, error) {
	data, err := json.Marshal(value)
	return string(data), err
}

func qaLoad[T any](db interface {
	Query(string, ...any) (*sql.Rows, error)
}, query string, args ...any) ([]T, error) {
	rows, err := db.Query(query, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	results := []T{}
	for rows.Next() {
		var payload string
		var value T
		if err := rows.Scan(&payload); err != nil {
			return nil, err
		}
		if err := json.Unmarshal([]byte(payload), &value); err != nil {
			return nil, fmt.Errorf("invalid persisted QA record: %w", err)
		}
		results = append(results, value)
	}
	return results, rows.Err()
}

func qaPut(tx *sql.Tx, table, id string, value any) error {
	data, err := qaJSON(value)
	if err != nil {
		return err
	}
	_, err = tx.Exec("INSERT INTO "+table+"(id,payload) VALUES(?,?) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload", id, data)
	return err
}

func qaSaveCase(tx *sql.Tx, c QACase) error {
	data, err := qaJSON(c)
	if err != nil {
		return err
	}
	_, err = tx.Exec("INSERT INTO qa_cases(plan_id,id,payload) VALUES(?,?,?) ON CONFLICT(plan_id,id) DO UPDATE SET payload=excluded.payload", c.PlanID, c.ID, data)
	return err
}

func qaEvent(tx *sql.Tx, kind string, value any) error {
	data, err := qaJSON(value)
	if err != nil {
		return err
	}
	_, err = tx.Exec("INSERT INTO qa_events(kind,payload,created_at) VALUES(?,?,?)", kind, data, qaNow())
	return err
}

func (s *QAStore) transaction(fn func(*sql.Tx) error) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer tx.Rollback()
	if err := fn(tx); err != nil {
		return err
	}
	return tx.Commit()
}

func qaCase(tx *sql.Tx, planID, caseID string) (QACase, error) {
	cases, err := qaLoad[QACase](tx, "SELECT payload FROM qa_cases WHERE plan_id=? AND id=?", planID, caseID)
	if err != nil {
		return QACase{}, err
	}
	if len(cases) != 1 {
		return QACase{}, errors.New("unknown QA plan/case")
	}
	return cases[0], nil
}

func qaCases(tx *sql.Tx, planID string) ([]QACase, error) {
	return qaLoad[QACase](tx, "SELECT payload FROM qa_cases WHERE plan_id=? ORDER BY rowid", planID)
}

func qaElapsed(c QACase) (int64, error) {
	start, err := time.Parse(time.RFC3339Nano, c.StartedAt)
	if err != nil {
		return 0, fmt.Errorf("invalid persisted case start time: %w", err)
	}
	return max(0, time.Since(start).Milliseconds()), nil
}

func (s *QAStore) CreatePlan(project, title, source string, cases []QACase) (QAPlan, error) {
	if !knowledgeName(project) || !qaText(project, 128) || !qaText(title, 256) || !qaText(source, 2048) || len(cases) == 0 || len(cases) > 200 {
		return QAPlan{}, errors.New("plan requires project ID, title <=256 bytes, source <=2048 bytes, and 1..200 cases")
	}
	ids := map[string]bool{}
	for _, c := range cases {
		if !knowledgeName(c.ID) || !qaText(c.ID, 128) || ids[c.ID] || !qaText(c.Title, 256) ||
			!qaText(c.Expected, 4096) || len(c.Dependencies) > 200 {
			return QAPlan{}, errors.New("case IDs must be unique; each case requires bounded title/expected and valid dependencies")
		}
		ids[c.ID] = true
	}
	deps := map[string][]string{}
	for _, c := range cases {
		for _, dep := range c.Dependencies {
			if !ids[dep] || dep == c.ID {
				return QAPlan{}, errors.New("case dependencies must reference other cases in the same plan")
			}
		}
		deps[c.ID] = c.Dependencies
	}
	visiting, visited := map[string]bool{}, map[string]bool{}
	var visit func(string) bool
	visit = func(id string) bool {
		if visiting[id] {
			return false
		}
		if visited[id] {
			return true
		}
		visiting[id] = true
		for _, dep := range deps[id] {
			if !visit(dep) {
				return false
			}
		}
		visiting[id], visited[id] = false, true
		return true
	}
	for id := range ids {
		if !visit(id) {
			return QAPlan{}, errors.New("case dependency cycle")
		}
	}
	plan := QAPlan{uuid.NewString(), project, title, source, qaNow()}
	err := s.transaction(func(tx *sql.Tx) error {
		var count int
		if err := tx.QueryRow("SELECT count(*) FROM qa_plans").Scan(&count); err != nil {
			return err
		}
		if count >= 100 {
			return errors.New("session ledger limit is 100 plans; use a new session")
		}
		if err := qaPut(tx, "qa_plans", plan.ID, plan); err != nil {
			return err
		}
		for _, c := range cases {
			c = QACase{PlanID: plan.ID, ID: c.ID, Title: c.Title, Expected: c.Expected,
				Dependencies: c.Dependencies, Status: "pending", Evidence: []string{}, UpdatedAt: plan.CreatedAt}
			if c.Dependencies == nil {
				c.Dependencies = []string{}
			}
			if err := qaSaveCase(tx, c); err != nil {
				return err
			}
		}
		return qaEvent(tx, "plan_created", plan)
	})
	return plan, err
}

func (s *QAStore) Next(planID string) (*QACase, error) {
	var selected *QACase
	err := s.transaction(func(tx *sql.Tx) error {
		running, err := qaLoad[QACase](tx, `SELECT payload FROM qa_cases WHERE json_extract(payload,'$.status')='running'`)
		if err != nil {
			return err
		}
		if len(running) > 0 {
			return errors.New("a case is already running; checkpoint/finish it first")
		}
		cases, err := qaCases(tx, planID)
		if err != nil {
			return err
		}
		if len(cases) == 0 {
			return errors.New("unknown or empty QA plan")
		}
		status := map[string]string{}
		for _, c := range cases {
			status[c.ID] = c.Status
		}
		for _, c := range cases {
			ready := c.Status == "pending"
			for _, dep := range c.Dependencies {
				ready = ready && status[dep] == "passed"
			}
			if !ready {
				continue
			}
			c.Status, c.Attempt, c.StartedAt, c.UpdatedAt = "running", c.Attempt+1, qaNow(), qaNow()
			c.Actual, c.Evidence = "", []string{}
			if err := qaSaveCase(tx, c); err != nil {
				return err
			}
			if err := qaEvent(tx, "case_started", c); err != nil {
				return err
			}
			selected = &c
			return nil
		}
		return nil
	})
	return selected, err
}

func (s *QAStore) Checkpoint(planID, caseID, checkpoint string) error {
	if !qaText(checkpoint, 4096) {
		return errors.New("checkpoint requires current step/state, remaining assertion and unknown side effects (<=4096 bytes)")
	}
	return s.transaction(func(tx *sql.Tx) error {
		c, err := qaCase(tx, planID, caseID)
		if err != nil {
			return err
		}
		if c.Status != "running" {
			return errors.New("only a running case can be checkpointed")
		}
		c.Checkpoint, c.UpdatedAt = checkpoint, qaNow()
		if err := qaSaveCase(tx, c); err != nil {
			return err
		}
		return qaEvent(tx, "checkpoint", c)
	})
}

func qaEvidence(tx *sql.Tx, ids []string) ([]QAReceipt, error) {
	if len(ids) == 0 || len(ids) > 20 {
		return nil, errors.New("evidence requires 1..20 actual receipt IDs from qa_receipts")
	}
	receipts := []QAReceipt{}
	seen := map[string]bool{}
	for _, id := range ids {
		if seen[id] {
			return nil, errors.New("duplicate evidence receipt")
		}
		seen[id] = true
		items, err := qaLoad[QAReceipt](tx, "SELECT payload FROM qa_receipts WHERE id=?", id)
		if err != nil {
			return nil, err
		}
		if len(items) != 1 || items[0].Status == "started" {
			return nil, errors.New("evidence receipt does not exist or has no confirmed tool outcome")
		}
		receipts = append(receipts, items[0])
	}
	return receipts, nil
}

func (s *QAStore) Finish(planID, caseID, status, actual string, evidence []string) error {
	if status != "passed" && status != "failed" && status != "blocked" && status != "skipped" {
		return errors.New("result status must be passed, failed, blocked or skipped")
	}
	if !qaText(actual, 4096) {
		return errors.New("actual result/block reason is required (<=4096 bytes)")
	}
	return s.transaction(func(tx *sql.Tx) error {
		c, err := qaCase(tx, planID, caseID)
		if err != nil {
			return err
		}
		if c.Status != "running" {
			return errors.New("only a running case can receive a result; interrupted cases require reconciliation")
		}
		if len(evidence) > 0 || status == "passed" || status == "failed" {
			receipts, err := qaEvidence(tx, evidence)
			if err != nil {
				return err
			}
			for _, r := range receipts {
				if r.PlanID != planID || r.CaseID != caseID || r.Attempt != c.Attempt ||
					(status == "passed" && r.Status != "success") {
					return errors.New("result evidence must belong to this case attempt; passing requires successful tool receipts")
				}
				if status == "passed" || status == "failed" {
					observation := false
					for _, r := range receipts {
						if r.Status == "uncertain" {
							return errors.New("unknown tool outcomes cannot establish a passed/failed assertion")
						}
						observation = observation || (r.Status == "success" && !strings.HasPrefix(r.Tool, "knowledge_") &&
							!strings.HasPrefix(r.Tool, "context_") && !strings.HasPrefix(r.Tool, "skill_"))
					}
					if !observation {
						return errors.New("passed/failed assertions require actual successful observation, not knowledge, skill loads or tool errors alone")
					}
				}
			}
		}
		c.Status, c.Actual, c.Evidence, c.UpdatedAt = status, actual, evidence, qaNow()
		elapsed, err := qaElapsed(c)
		if err != nil {
			return err
		}
		c.ElapsedMS += elapsed
		if c.Evidence == nil {
			c.Evidence = []string{}
		}
		if err := qaSaveCase(tx, c); err != nil {
			return err
		}
		return qaEvent(tx, "case_finished", c)
	})
}

func (s *QAStore) Interrupt(reason string) error {
	return s.transaction(func(tx *sql.Tx) error {
		cases, err := qaLoad[QACase](tx, `SELECT payload FROM qa_cases WHERE json_extract(payload,'$.status')='running'`)
		if err != nil {
			return err
		}
		for _, c := range cases {
			c.Status, c.Actual, c.UpdatedAt = "interrupted", reason, qaNow()
			elapsed, err := qaElapsed(c)
			if err != nil {
				return err
			}
			c.ElapsedMS += elapsed
			if err := qaSaveCase(tx, c); err != nil {
				return err
			}
			if err := qaEvent(tx, "case_interrupted", c); err != nil {
				return err
			}
		}
		return nil
	})
}

func (s *QAStore) Reconcile(planID, caseID, decision, note string, evidence []string) error {
	if (decision != "pending" && decision != "blocked" && decision != "skipped") || !qaText(note, 4096) {
		return errors.New("reconcile requires pending/blocked/skipped and an explicit current-state/side-effect assessment")
	}
	return s.transaction(func(tx *sql.Tx) error {
		c, err := qaCase(tx, planID, caseID)
		if err != nil {
			return err
		}
		if c.Status != "interrupted" && c.Status != "blocked" && c.Status != "failed" {
			return errors.New("only interrupted, blocked or failed cases can be reconciled")
		}
		if decision == "pending" || len(evidence) > 0 {
			receipts, err := qaEvidence(tx, evidence)
			if err != nil {
				return err
			}
			for _, r := range receipts {
				started, startErr := time.Parse(time.RFC3339Nano, r.StartedAt)
				interrupted, interruptErr := time.Parse(time.RFC3339Nano, c.UpdatedAt)
				if err := errors.Join(startErr, interruptErr); err != nil {
					return err
				}
				if r.Status != "success" || !started.After(interrupted) ||
					(r.PlanID != "" && (r.PlanID != c.PlanID || r.CaseID != c.ID)) || strings.HasPrefix(r.Tool, "knowledge_") ||
					strings.HasPrefix(r.Tool, "skill_") || strings.HasPrefix(r.Tool, "context_") {
					return errors.New("resumption requires new successful observation receipts after interruption, not old results or knowledge")
				}
			}
		}
		c.Status, c.Checkpoint, c.UpdatedAt = decision, note, qaNow()
		if err := qaSaveCase(tx, c); err != nil {
			return err
		}
		return qaEvent(tx, "case_reconciled", map[string]any{"case": c, "evidence": evidence})
	})
}

func (s *QAStore) StartReceipt(tool, callID string) (QAReceipt, error) {
	return s.newReceipt(tool, callID, "started", "")
}

func (s *QAStore) RejectReceipt(tool, callID, reason string) error {
	_, err := s.newReceipt(tool, callID, "rejected", fmt.Sprintf("%x", sha256.Sum256([]byte(reason))))
	return err
}

func (s *QAStore) newReceipt(tool, callID, status, hash string) (QAReceipt, error) {
	r := QAReceipt{ID: uuid.NewString(), Tool: tool, CallID: callID, Status: status, StartedAt: qaNow(), SHA256: hash}
	if status == "rejected" {
		r.FinishedAt = r.StartedAt
	}
	err := s.transaction(func(tx *sql.Tx) error {
		r.Project = s.project
		cases, err := qaLoad[QACase](tx, `SELECT payload FROM qa_cases WHERE json_extract(payload,'$.status')='running'`)
		if err != nil {
			return err
		}
		if len(cases) == 1 {
			r.PlanID, r.CaseID, r.Attempt = cases[0].PlanID, cases[0].ID, cases[0].Attempt
		}
		if err := qaPut(tx, "qa_receipts", r.ID, r); err != nil {
			return err
		}
		if r.Status == "rejected" && qaExecutionReceipt(r) {
			return qaCaptureExecution(tx, []QAReceipt{r})
		}
		return nil
	})
	return r, err
}

func (s *QAStore) EndReceipt(r QAReceipt, result string, executionErr error, canceled bool) error {
	r.Status = "success"
	if executionErr != nil {
		r.Status = "error"
		r.ErrorSHA256 = fmt.Sprintf("%x", sha256.Sum256([]byte(executionErr.Error())))
	}
	if canceled {
		r.Status = "uncertain"
	}
	r.FinishedAt, r.SHA256 = qaNow(), fmt.Sprintf("%x", sha256.Sum256([]byte(result)))
	started, err := time.Parse(time.RFC3339Nano, r.StartedAt)
	if err != nil {
		return err
	}
	r.DurationMS = max(0, time.Since(started).Milliseconds())
	return s.transaction(func(tx *sql.Tx) error {
		if err := qaPut(tx, "qa_receipts", r.ID, r); err != nil {
			return err
		}
		if qaExecutionReceipt(r) {
			if err := qaCaptureExecution(tx, []QAReceipt{r}); err != nil {
				return fmt.Errorf("retain execution evidence: %w", err)
			}
		}
		if r.Status != "success" || (r.Tool != "knowledge_search" && r.Tool != "knowledge_read") {
			return nil
		}
		var excerpts []knowledgeExcerpt
		if r.Tool == "knowledge_read" {
			var excerpt knowledgeExcerpt
			if err := json.Unmarshal([]byte(result), &excerpt); err != nil {
				return fmt.Errorf("audit knowledge source: %w", err)
			}
			excerpts = []knowledgeExcerpt{excerpt}
		} else if err := json.Unmarshal([]byte(result), &excerpts); err != nil {
			return fmt.Errorf("audit knowledge sources: %w", err)
		}
		for _, e := range excerpts {
			if !knowledgeName(e.Project) || !knowledgeName(e.File) || !strings.HasSuffix(e.File, ".md") || len(e.SHA256) != 64 {
				return errors.New("knowledge tool returned invalid source identity/hash; retrieval was not counted as evidence")
			}
			id := r.ID + ":" + e.File
			if err := qaPut(tx, "qa_sources", id, QASource{r.ID, e.Project, e.File, e.SHA256}); err != nil {
				return err
			}
		}
		return nil
	})
}

func (s *QAStore) Recover() error {
	if err := s.Interrupt("host/session restarted; reconcile current state and unknown side effects before resuming"); err != nil {
		return err
	}
	if err := s.transaction(func(tx *sql.Tx) error {
		receipts, err := qaLoad[QAReceipt](tx, `SELECT payload FROM qa_receipts WHERE json_extract(payload,'$.status')='started'`)
		if err != nil {
			return err
		}
		for _, r := range receipts {
			r.Status, r.FinishedAt = "uncertain", qaNow()
			if err := qaPut(tx, "qa_receipts", r.ID, r); err != nil {
				return err
			}
		}
		return nil
	}); err != nil {
		return err
	}
	if err := s.CaptureExploration(0); err != nil {
		return err
	}
	return s.CaptureExecution()
}
