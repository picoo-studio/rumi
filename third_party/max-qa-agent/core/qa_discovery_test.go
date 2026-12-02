package core

import (
	"crypto/sha256"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func discoveryProposal(project string, evidence ...string) QACandidate {
	return QACandidate{
		Project: project, Title: "商品页面探索",
		Phenomenon: "synthetic fixture quantity=2; not an actual page",
		Hypothesis: "cause not established", Procedure: "inspect actual fixture; do not replay actions",
		Applicability: "synthetic v1 only", Limitations: "no device/business coverage or time-saving claim",
		Evidence: evidence,
	}
}

func TestQAExecutionEvidenceAutomaticallyCapturedAndCurated(t *testing.T) {
	dir, s := testQAStore(t)
	plan := testQAPlan(t, s)
	if _, err := s.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	first := testQAReceipt(t, s, "probe_observe")
	testQAReceipt(t, s, "knowledge_read")
	for range 20 {
		testQAReceipt(t, s, "probe_observe")
	}
	if err := s.RejectReceipt("probe_observe", "bad", "bad arguments"); err != nil {
		t.Fatal(err)
	}
	unknown, err := s.StartReceipt("probe_submit", "unknown")
	if err != nil {
		t.Fatal(err)
	}
	if err := s.EndReceipt(unknown, "", nil, true); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot(plan.ID)
	if err != nil || len(state.Candidates) != 3 || len(state.Candidates[0].Evidence)+len(state.Candidates[1].Evidence)+len(state.Candidates[2].Evidence) != 22 {
		t.Fatalf("execution evidence was not grouped, or invalid outcomes were included: %+v %v", state.Candidates, err)
	}
	for _, c := range state.Candidates {
		if c.Project != "restaurant" || c.Origin != "execution" || !c.NeedsCuration ||
			c.PlanID != plan.ID || c.CaseID != "A" || c.Attempt != 1 || len(c.Evidence) > 20 {
			t.Fatalf("incorrect candidate scope: %+v", c)
		}
		if err := s.ReviewCandidate(c.ID, "approved", "blind approval"); err == nil {
			t.Fatal("uncurated execution index was approved")
		}
	}
	draft := state.Candidates[2]
	if state.Candidates[0].Kind != "error" {
		t.Fatal("rejected call was not retained as a distinct uncurated error index")
	}
	proposal := discoveryProposal("restaurant", draft.Evidence...)
	proposal.PlanID, proposal.CaseID = plan.ID, "A"
	if _, err := s.CreateCandidate(proposal); err == nil {
		t.Fatal("running case was curated prematurely")
	}
	args, _ := json.Marshal(map[string]any{"plan_id": plan.ID, "case_id": "A", "status": "blocked",
		"actual": "fixture interrupted", "evidence": []string{first.ID}})
	output, err := (&QATool{store: s}).Execute("result", "result", string(args), time.Second)
	if err != nil || !strings.Contains(output, draft.ID) || !strings.Contains(output, "learning_attention") {
		t.Fatalf("completion did not prompt automatic curation: %s %v", output, err)
	}
	curated, err := s.CreateCandidate(proposal)
	if err != nil || curated.ID != draft.ID || curated.CreatedAt != draft.CreatedAt || curated.NeedsCuration || curated.Attempt != 1 {
		t.Fatalf("exact execution evidence was not refined in place: %+v %v", curated, err)
	}
	if err := s.CaptureExecution(); err != nil {
		t.Fatal(err)
	}
	s.Close()
	s, err = OpenQAStore(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.Recover(); err != nil {
		t.Fatal(err)
	}
	state, err = s.Snapshot(plan.ID)
	if err != nil || len(state.Candidates) != 3 {
		t.Fatalf("capture or recovery duplicated execution evidence: %+v %v", state.Candidates, err)
	}
}

func TestQAExecutionEvidenceHistoricalBackfill(t *testing.T) {
	_, s := testQAStore(t)
	plan := testQAPlan(t, s)
	if _, err := s.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	receipt := testQAReceipt(t, s, "probe_observe")
	if err := s.transaction(func(tx *sql.Tx) error {
		_, err := tx.Exec("DELETE FROM qa_candidates")
		return err
	}); err != nil {
		t.Fatal(err)
	}
	if err := s.CaptureExecution(); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot(plan.ID)
	if err != nil || len(state.Candidates) != 1 || state.Candidates[0].Evidence[0] != receipt.ID {
		t.Fatalf("historical execution evidence not restored: %+v %v", state.Candidates, err)
	}
}

func TestQAExecutionScopeConflictDoesNotLoseReceipt(t *testing.T) {
	_, s := testQAStore(t)
	plan := testQAPlan(t, s)
	if _, err := s.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	s.SetProject("other-project")
	receipt := testQAReceipt(t, s, "probe_observe")
	state, err := s.Snapshot(plan.ID)
	if err != nil || len(state.Candidates) != 0 || state.Metrics.ToolCalls != 1 ||
		len(state.Receipts) != 1 || state.Receipts[0].ID != receipt.ID || state.Receipts[0].Status != "success" {
		t.Fatalf("scope conflict merged evidence or lost the confirmed receipt: %+v %v", state.Metrics, err)
	}
	var conflicts int
	if err := s.transaction(func(tx *sql.Tx) error {
		return tx.QueryRow("SELECT count(*) FROM qa_events WHERE kind='execution_evidence_scope_conflict'").Scan(&conflicts)
	}); err != nil || conflicts != 1 {
		t.Fatalf("scope conflict not explicitly recorded: count=%d err=%v", conflicts, err)
	}
}

func TestQAExecutionHistoricalReadOnlySnapshot(t *testing.T) {
	source := os.Getenv("MAX_QA_EXECUTION_HISTORY_DIR")
	if source == "" {
		t.Skip("set MAX_QA_EXECUTION_HISTORY_DIR to check an existing local ledger")
	}
	path, err := filepath.Abs(filepath.Join(source, "qa.db"))
	if err != nil {
		t.Fatal(err)
	}
	uri := (&url.URL{Scheme: "file", Path: path}).String() + "?mode=ro"
	db, err := sql.Open("sqlite", uri)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	dir := t.TempDir()
	if _, err := db.Exec("VACUUM INTO ?", filepath.Join(dir, "qa.db")); err != nil {
		t.Fatalf("create isolated read-only ledger snapshot: %v", err)
	}
	s, err := OpenQAStore(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	before, err := s.Snapshot("")
	if err != nil {
		t.Fatal(err)
	}
	if err := s.CaptureExecution(); err != nil {
		t.Fatal(err)
	}
	after, err := s.Snapshot("")
	if err != nil {
		t.Fatal(err)
	}
	beforeCases, _ := json.Marshal(before.Cases)
	afterCases, _ := json.Marshal(after.Cases)
	if string(beforeCases) != string(afterCases) || before.Metrics.ToolCalls != after.Metrics.ToolCalls ||
		before.Metrics.RejectedToolCalls != after.Metrics.RejectedToolCalls {
		t.Fatal("backfill modified case states or tool receipt metrics")
	}
	newCount := len(after.Candidates) - len(before.Candidates)
	if newCount <= 0 {
		t.Fatal("historical ledger did not produce new case evidence indexes")
	}
	if err := s.CaptureExecution(); err != nil {
		t.Fatal(err)
	}
	again, err := s.Snapshot("")
	if err != nil || len(again.Candidates) != len(after.Candidates) {
		t.Fatal("historical backfill is not idempotent")
	}
	t.Logf("isolated snapshot: created %d new execution evidence indexes; case state and receipt counts unchanged", newCount)
}

func TestQAExplorationCuratesWithoutInventingCases(t *testing.T) {
	dir, s := testQAStore(t)
	knowledgeDir, knowledge := testKnowledge(t)
	s.SetProject("restaurant")
	receipt := testQAReceipt(t, s, "probe_observe")
	if err := s.CaptureExploration(0); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot("")
	if err != nil || len(state.Plans) != 0 || len(state.Cases) != 0 || len(state.Candidates) != 1 {
		t.Fatalf("exploration was lost or invented test cases: %+v %v", state, err)
	}
	draft := state.Candidates[0]
	if !draft.NeedsCuration || draft.Origin != "exploration" || draft.State != "proposed" {
		t.Fatal("automatic indexes were presented as verified knowledge")
	}
	if err := s.ReviewCandidate(draft.ID, "approved", "blindly approve indexes"); err == nil {
		t.Fatal("uncurated indexes were approved")
	}
	if _, err := s.PublishCandidate(draft.ID, knowledgeDir, ""); err == nil {
		t.Fatal("uncurated indexes were published")
	}
	preview, err := s.CandidatePreview(draft.ID)
	if err != nil || !strings.Contains(preview, "UNCURATED") || strings.Contains(preview, "Case expected") {
		t.Fatalf("preview lost uncurated/non-case distinction: %s %v", preview, err)
	}
	s.Close()
	s, err = OpenQAStore(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.Recover(); err != nil {
		t.Fatal(err)
	}
	s.SetProject("restaurant")
	proposal := discoveryProposal("restaurant", receipt.ID)
	input := map[string]any{
		"candidate_id": draft.ID, "project": proposal.Project, "title": proposal.Title,
		"phenomenon": proposal.Phenomenon, "hypothesis": proposal.Hypothesis, "procedure": proposal.Procedure,
		"applicability": proposal.Applicability, "limitations": proposal.Limitations, "evidence": proposal.Evidence,
	}
	args, _ := json.Marshal(input)
	tool := &QATool{store: s}
	result, err := tool.Execute("discovery", "curate", string(args), time.Second)
	if err != nil {
		t.Fatal(err)
	}
	var curated QACandidate
	if err := json.Unmarshal([]byte(result), &curated); err != nil {
		t.Fatal(err)
	}
	if curated.ID != draft.ID || curated.NeedsCuration || curated.State != "proposed" ||
		curated.PlanID != "" || curated.Actual != "" || curated.CreatedAt != draft.CreatedAt {
		t.Fatalf("refinement fabricated a result, changed identity or granted approval: %+v", curated)
	}
	if _, err := s.CreateDiscovery("", proposal); err == nil {
		t.Fatal("duplicate curated proposal accepted without new evidence")
	}
	if err := s.ReviewCandidate(curated.ID, "approved", "checked synthetic evidence and version only"); err != nil {
		t.Fatal(err)
	}
	preview, err = s.CandidatePreview(curated.ID)
	if err != nil {
		t.Fatal(err)
	}
	hash := fmt.Sprintf("%x", sha256.Sum256([]byte(preview)))
	name, err := s.PublishCandidate(curated.ID, knowledgeDir, hash)
	if err != nil {
		t.Fatal(err)
	}
	actual, err := os.ReadFile(filepath.Join(knowledgeDir, "restaurant", name))
	if err != nil || string(actual) != preview {
		t.Fatal("exploration did not publish the exact reviewed preview")
	}
	found, err := knowledge.Execute("search", "retrieve", `{"project":"restaurant","query":"商品页面探索"}`, time.Second)
	if err != nil || !strings.Contains(found, name) {
		t.Fatalf("reviewed exploration was not reusable: %s %v", found, err)
	}
	if err := s.CaptureExploration(0); err != nil {
		t.Fatal(err)
	}
	state, err = s.Snapshot("")
	if err != nil || len(state.Candidates) != 1 || state.Metrics.Candidates["published"] != 1 || len(state.Cases) != 0 {
		t.Fatal("recovery/capture duplicated learning or invented business verdicts")
	}
}

func TestQAExplorationScopesAndRecovery(t *testing.T) {
	dir, s := testQAStore(t)
	s.SetProject("restaurant")
	first := testQAReceipt(t, s, "probe_observe")
	cursor, err := s.ReceiptCursor()
	if err != nil {
		t.Fatal(err)
	}
	for range 21 {
		testQAReceipt(t, s, "probe_observe")
	}
	reference := testQAReceipt(t, s, "knowledge_read")
	uncertain, err := s.StartReceipt("probe_submit", "unknown")
	if err != nil {
		t.Fatal(err)
	}
	if err := s.EndReceipt(uncertain, "", nil, true); err != nil {
		t.Fatal(err)
	}
	if err := s.RejectReceipt("probe_observe", "rejected", "invalid arguments"); err != nil {
		t.Fatal(err)
	}
	s.SetProject("")
	testQAReceipt(t, s, "probe_observe")
	if err := s.CaptureExploration(cursor); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot("")
	if err != nil || len(state.Candidates) != 3 {
		t.Fatalf("capture did not split <=20 evidence records without truncating: %+v %v", state, err)
	}
	count := 0
	for _, c := range state.Candidates {
		count += len(c.Evidence)
		if c.Project != "restaurant" || !c.NeedsCuration {
			t.Fatal("unknown/mixed project or uncertain evidence was promoted")
		}
	}
	if count != 22 {
		t.Fatalf("lost or included ineligible receipts: %d", count)
	}
	s.SetProject("retail")
	if _, err := s.CreateDiscovery("", discoveryProposal("restaurant", first.ID)); err == nil {
		t.Fatal("model overrode the host-resolved project")
	}
	if _, err := s.CreateDiscovery("", discoveryProposal("retail", first.ID)); err == nil {
		t.Fatal("foreign-project evidence was relabelled")
	}
	s.SetProject("restaurant")
	for _, invalid := range []QAReceipt{uncertain, reference} {
		if _, err := s.CreateDiscovery("", discoveryProposal("restaurant", invalid.ID)); err == nil {
			t.Fatal("unknown outcome or reference text became a confirmed exploration")
		}
	}
	for _, draft := range state.Candidates {
		if len(draft.Evidence) > 1 {
			if _, err := s.CreateDiscovery(draft.ID, discoveryProposal("restaurant", draft.Evidence[0])); err == nil {
				t.Fatal("refinement silently discarded unprocessed evidence")
			}
		}
	}
	s.Close()
	recovered, err := OpenQAStore(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer recovered.Close()
	if err := recovered.Recover(); err != nil {
		t.Fatal(err)
	}
	state, err = recovered.Snapshot("")
	if err != nil || len(state.Candidates) != 4 {
		t.Fatal("restart lost successful evidence from before the turn cursor or duplicated captured records")
	}
	recovered.SetProject("restaurant")
	plan := testQAPlan(t, recovered)
	if _, err := recovered.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	bound := testQAReceipt(t, recovered, "probe_observe")
	if _, err := recovered.CreateDiscovery("", discoveryProposal("restaurant", bound.ID)); err == nil {
		t.Fatal("case-bound evidence was relabelled as unrelated exploration")
	}
}

func TestQAExplorationRetainsIndexesAtCuratedLimit(t *testing.T) {
	dir, s := testQAStore(t)
	s.SetProject("restaurant")
	for range 200 {
		r := testQAReceipt(t, s, "probe_observe")
		if _, err := s.CreateDiscovery("", discoveryProposal("restaurant", r.ID)); err != nil {
			t.Fatal(err)
		}
	}
	last := testQAReceipt(t, s, "probe_observe")
	if err := s.CaptureExploration(0); err != nil {
		t.Fatal(err)
	}
	s.Close()
	recovered, err := OpenQAStore(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer recovered.Close()
	if err := recovered.Recover(); err != nil {
		t.Fatalf("capacity made the persisted session unrecoverable: %v", err)
	}
	recovered.SetProject("restaurant")
	state, err := recovered.Snapshot("")
	if err != nil || len(state.Candidates) != 200 || state.Metrics.Candidates["proposed"] != 201 {
		t.Fatal("latest-200 view or complete retained count is wrong")
	}
	raw := state.Candidates[0]
	if !raw.NeedsCuration || len(raw.Evidence) != 1 || raw.Evidence[0] != last.ID {
		t.Fatal("new tool evidence was discarded at the curated-proposal limit")
	}
	if _, err := recovered.CreateDiscovery(raw.ID, discoveryProposal("restaurant", last.ID)); err == nil {
		t.Fatal("curated-proposal limit was silently bypassed")
	}
}

func TestQAHostCapturesAndRestoresExplorationWithoutExtraModelRequests(t *testing.T) {
	for _, input := range []string{"餐饮页面探索", "不指定项目的页面探索", "餐饮和零售都看看"} {
		t.Run(input, func(t *testing.T) {
			knowledgeDir, _ := testKnowledge(t)
			var requests atomic.Int32
			model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				n := requests.Add(1)
				if n == 3 && input == "餐饮页面探索" {
					var body map[string]any
					if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
						t.Error(err)
					}
					encoded, _ := json.Marshal(body["messages"])
					if !strings.Contains(string(encoded), "learning_attention") || !strings.Contains(string(encoded), "qa_discovery") {
						t.Error("restored model received no actual exploration draft")
					}
				}
				w.Header().Set("Content-Type", "text/event-stream")
				if n == 1 {
					fmt.Fprint(w, "data: {\"id\":\"explore\",\"object\":\"chat.completion.chunk\",\"model\":\"test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"observe-fixture\",\"type\":\"function\",\"function\":{\"name\":\"probe_observe\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n")
				} else {
					fmt.Fprint(w, "data: {\"id\":\"explore\",\"object\":\"chat.completion.chunk\",\"model\":\"test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Fixture observed; no business assertion.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
				}
			}))
			defer model.Close()
			config := Config{Knowledge: knowledgeDir, Skills: t.TempDir(), Module: ModelConfig{
				BaseUrl: model.URL, Models: []string{"test"}, IsChatModel: true,
			}}
			hook := func(tm *ToolManager, pm *PluginManager) { tm.AddTool("probe", &qaProbeTool{}) }
			dir := t.TempDir()
			session := NewSession(dir, config, hook, nil)
			if _, err := session.Post(input, "test", nil); err != nil {
				session.Close()
				t.Fatal(err)
			}
			state, err := session.QA().Snapshot("")
			session.Close()
			expected := 0
			if input == "餐饮页面探索" {
				expected = 1
			}
			if err != nil || len(state.Candidates) != expected || len(state.Plans) != 0 {
				t.Fatalf("scope lost or exploration fabricated a plan: %+v %v", state, err)
			}
			resumed := ResumeSession(dir, config, hook, nil)
			defer resumed.Close()
			if _, err := resumed.Post("继续整理已有记录，不操作设备", "test", nil); err != nil {
				t.Fatal(err)
			}
			if requests.Load() != 3 {
				t.Fatalf("automatic indexing triggered additional model calls: %d", requests.Load())
			}
		})
	}
}
