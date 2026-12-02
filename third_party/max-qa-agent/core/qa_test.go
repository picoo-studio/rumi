package core

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

func testQAStore(t *testing.T) (string, *QAStore) {
	t.Helper()
	dir := t.TempDir()
	store, err := OpenQAStore(dir)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { store.Close() })
	return dir, store
}

func testQAPlan(t *testing.T, s *QAStore, cases ...QACase) QAPlan {
	t.Helper()
	if len(cases) == 0 {
		cases = []QACase{{ID: "A", Title: "verify observed value", Expected: "quantity=2"}}
	}
	plan, err := s.CreatePlan("restaurant", "original test cases", "user-provided fixture v1", cases)
	if err != nil {
		t.Fatal(err)
	}
	return plan
}

func testQAReceipt(t *testing.T, s *QAStore, tool string) QAReceipt {
	t.Helper()
	r, err := s.StartReceipt(tool, "call-"+fmt.Sprint(time.Now().UnixNano()))
	if err != nil {
		t.Fatal(err)
	}
	result := `{"quantity":2}`
	if tool == "knowledge_read" {
		result = fmt.Sprintf(`{"project":"restaurant","file":"methods.md","sha256":"%x","line":1,"column":1,"text":"reference only"}`, sha256.Sum256([]byte("reference only")))
	}
	if err := s.EndReceipt(r, result, nil, false); err != nil {
		t.Fatal(err)
	}
	return r
}

func TestQAUncleanRestartPreservesUnknownOperation(t *testing.T) {
	dir, s := testQAStore(t)
	plan := testQAPlan(t, s)
	if _, err := s.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	if err := s.Checkpoint(plan.ID, "A", "submit may have happened; do not replay"); err != nil {
		t.Fatal(err)
	}
	if _, err := s.StartReceipt("probe_submit", "unconfirmed-call"); err != nil {
		t.Fatal(err)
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
	state, err := recovered.Snapshot(plan.ID)
	if err != nil || state.Cases[0].Status != "interrupted" || state.Receipts[0].Status != "uncertain" ||
		!strings.Contains(state.Cases[0].Checkpoint, "do not replay") {
		t.Fatalf("unknown side effect lost on recovery: %+v %v", state, err)
	}
	if next, err := recovered.Next(plan.ID); err != nil || next != nil {
		t.Fatal("crash recovery replayed an unknown operation")
	}
}

func TestQALedgerDependenciesAndEvidenceRecovery(t *testing.T) {
	dir, s := testQAStore(t)
	plan := testQAPlan(t, s,
		QACase{ID: "A", Title: "blocked precondition", Expected: "precondition ready"},
		QACase{ID: "B", Title: "dependent case", Expected: "A passed", Dependencies: []string{"A"}},
		QACase{ID: "C", Title: "independent case", Expected: "quantity=2"},
		QACase{ID: "D", Title: "interrupt and resume", Expected: "quantity=2", Dependencies: []string{"C"}},
	)
	next, err := s.Next(plan.ID)
	if err != nil || next == nil || next.ID != "A" {
		t.Fatalf("first case: %+v %v", next, err)
	}
	if _, err := s.Next(plan.ID); err == nil {
		t.Fatal("two cases were allowed to run concurrently")
	}
	if err := s.Finish(plan.ID, "A", "blocked", "environment unavailable", nil); err != nil {
		t.Fatal(err)
	}
	next, err = s.Next(plan.ID)
	if err != nil || next == nil || next.ID != "C" {
		t.Fatalf("blocked dependency stopped an independent case: %+v %v", next, err)
	}
	if err := s.Finish(plan.ID, "C", "passed", "quantity=2", nil); err == nil {
		t.Fatal("unsupported pass without actual receipts")
	}
	knowledge := testQAReceipt(t, s, "knowledge_read")
	if err := s.Finish(plan.ID, "C", "passed", "quantity=2", []string{knowledge.ID}); err == nil {
		t.Fatal("knowledge text treated as business assertion evidence")
	}
	observation := testQAReceipt(t, s, "probe_observe")
	if err := s.Finish(plan.ID, "C", "passed", "quantity=2 matches expected", []string{observation.ID}); err != nil {
		t.Fatal(err)
	}
	next, err = s.Next(plan.ID)
	if err != nil || next == nil || next.ID != "D" {
		t.Fatalf("passed dependency did not unlock D: %+v %v", next, err)
	}
	if err := s.Checkpoint(plan.ID, "D", "step 2; submit outcome unknown; observe before any replay"); err != nil {
		t.Fatal(err)
	}
	old := testQAReceipt(t, s, "probe_observe")
	if err := s.Interrupt("user canceled; side effects unknown"); err != nil {
		t.Fatal(err)
	}
	if next, err := s.Next(plan.ID); err != nil || next != nil {
		t.Fatalf("interrupted/dependency-blocked case auto-replayed: %+v %v", next, err)
	}
	if err := s.Reconcile(plan.ID, "D", "pending", "claimed safe without fresh observation", []string{old.ID}); err == nil {
		t.Fatal("old observation permitted side-effect replay")
	}
	fresh := testQAReceipt(t, s, "probe_observe")
	if err := s.Reconcile(plan.ID, "D", "pending", "fresh observation confirms no submit occurred; authorized assertion can resume", []string{fresh.ID}); err != nil {
		t.Fatal(err)
	}
	next, err = s.Next(plan.ID)
	if err != nil || next == nil || next.Attempt != 2 || !strings.Contains(next.Checkpoint, "fresh observation") {
		t.Fatalf("checkpoint/attempt did not survive requeue: %+v %v", next, err)
	}
	if err := s.Finish(plan.ID, "D", "passed", "quantity=2", []string{old.ID}); err == nil {
		t.Fatal("earlier attempt receipt accepted for current pass")
	}
	current := testQAReceipt(t, s, "probe_observe")
	if err := s.Finish(plan.ID, "D", "passed", "quantity=2", []string{current.ID}); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot(plan.ID)
	if err != nil || state.Metrics.Attempts != 4 || state.Metrics.Interruptions != 1 ||
		state.Metrics.Cases["passed"] != 2 || state.Metrics.Cases["blocked"] != 1 || state.Metrics.Cases["pending"] != 1 {
		t.Fatalf("measured counts do not match actual transitions: %+v %v", state.Metrics, err)
	}
	metrics, err := ReadQAMetrics(dir)
	if err != nil || metrics.Attempts != state.Metrics.Attempts {
		t.Fatalf("read-only persisted metrics: %+v %v", metrics, err)
	}
}

func TestQADependencyWaitReportingAndRecovery(t *testing.T) {
	_, s := testQAStore(t)
	plan := testQAPlan(t, s,
		QACase{ID: "A", Title: "prerequisite", Expected: "ready"},
		QACase{ID: "B", Title: "dependent", Expected: "A passed", Dependencies: []string{"A"}},
		QACase{ID: "C", Title: "transitive", Expected: "B passed", Dependencies: []string{"B"}},
		QACase{ID: "D", Title: "independent", Expected: "ready"},
	)
	next, err := s.Next(plan.ID)
	if err != nil || next == nil || next.ID != "A" {
		t.Fatalf("claim A: %+v %v", next, err)
	}
	receipt := testQAReceipt(t, s, "probe_observe")
	if err := s.Finish(plan.ID, "A", "failed", "prerequisite did not match", []string{receipt.ID}); err != nil {
		t.Fatal(err)
	}
	next, err = s.Next(plan.ID)
	if err != nil || next == nil || next.ID != "D" {
		t.Fatalf("independent case should run: %+v %v", next, err)
	}
	if err := s.Finish(plan.ID, "D", "blocked", "environment unavailable", nil); err != nil {
		t.Fatal(err)
	}
	next, err = s.Next(plan.ID)
	if err != nil || next != nil {
		t.Fatalf("dependent cases must not run: %+v %v", next, err)
	}
	tool := &QATool{store: s}
	status, err := tool.Execute("status", "status", `{"plan_id":"`+plan.ID+`"}`, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	var response struct {
		Cases []QACase `json:"cases"`
	}
	if err := json.Unmarshal([]byte(status), &response); err != nil {
		t.Fatal(err)
	}
	if len(response.Cases) != 4 ||
		response.Cases[1].Status != "pending" || response.Cases[1].Attempt != 0 ||
		len(response.Cases[1].UnmetDependencies) != 1 || response.Cases[1].UnmetDependencies[0] != (QADependencyState{ID: "A", Status: "failed"}) ||
		len(response.Cases[2].UnmetDependencies) != 1 || response.Cases[2].UnmetDependencies[0] != (QADependencyState{ID: "B", Status: "pending"}) {
		t.Fatalf("missing dependency details: %s", status)
	}
	if err := s.Finish(plan.ID, "B", "blocked", "dependency failed", nil); err == nil {
		t.Fatal("pending dependent was incorrectly recorded as executed")
	}
	fresh := testQAReceipt(t, s, "probe_observe")
	if err := s.Reconcile(plan.ID, "A", "pending", "current state checked before retry", []string{fresh.ID}); err != nil {
		t.Fatal(err)
	}
	next, err = s.Next(plan.ID)
	if err != nil || next == nil || next.ID != "A" {
		t.Fatalf("retry A: %+v %v", next, err)
	}
	receipt = testQAReceipt(t, s, "probe_observe")
	if err := s.Finish(plan.ID, "A", "passed", "prerequisite now ready", []string{receipt.ID}); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot(plan.ID)
	if err != nil || state.Cases[1].Status != "pending" || len(state.Cases[1].UnmetDependencies) != 0 {
		t.Fatalf("stale dependency wait after recovery: %+v %v", state.Cases, err)
	}
	next, err = s.Next(plan.ID)
	if err != nil || next == nil || next.ID != "B" {
		t.Fatalf("dependency recovery did not unlock B: %+v %v", next, err)
	}
}

func TestQAPlanValidationAndAtomicClaim(t *testing.T) {
	_, s := testQAStore(t)
	for _, cases := range [][]QACase{
		{},
		{{ID: "A", Title: "A", Expected: "x", Dependencies: []string{"missing"}}},
		{{ID: "A", Title: "A", Expected: "x", Dependencies: []string{"B"}}, {ID: "B", Title: "B", Expected: "x", Dependencies: []string{"A"}}},
		{{ID: "A", Title: "A", Expected: "x"}, {ID: "A", Title: "duplicate", Expected: "x"}},
	} {
		if _, err := s.CreatePlan("restaurant", "test", "source", cases); err == nil {
			t.Fatal("invalid case list/dependency graph accepted")
		}
	}
	plan := testQAPlan(t, s)
	var claims atomic.Int32
	var wg sync.WaitGroup
	for range 8 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if next, err := s.Next(plan.ID); err == nil && next != nil {
				claims.Add(1)
			}
		}()
	}
	wg.Wait()
	if claims.Load() != 1 {
		t.Fatalf("atomic scheduler claimed %d cases", claims.Load())
	}
}

type qaProbeTool struct {
	calls int
	after func()
}

func (p *qaProbeTool) NameSpace() string { return "probe" }
func (p *qaProbeTool) Close()            {}
func (p *qaProbeTool) Execute(string, string, string, time.Duration) (string, error) {
	p.calls++
	if p.after != nil {
		p.after()
	}
	return `{"quantity":2,"scope":"synthetic fixture, not device or business execution"}`, nil
}
func (p *qaProbeTool) Functions() ([]ToolDescriptor, error) {
	strict := true
	return []ToolDescriptor{{Name: "observe", Strict: &strict, Description: "Read synthetic fixture v1 quantity. Call with exactly {}. No fixture, limit or other parameter is accepted. No device or business execution.", InputSchema: map[string]any{
		"type": "object", "properties": map[string]any{}, "required": []string{}, "additionalProperties": false,
	}}}, nil
}

func TestQAAuditPersistsActualCallsAndFailsExplicitly(t *testing.T) {
	for _, failAfter := range []bool{false, true} {
		t.Run(fmt.Sprint(failAfter), func(t *testing.T) {
			dir, s := testQAStore(t)
			tm := newToolManager(newWorkspace(dir))
			tm.audit = s
			probe := &qaProbeTool{}
			tm.AddTool("probe", probe)
			if failAfter {
				probe.after = func() { s.Close() }
			} else {
				s.Close()
			}
			if _, err := tm.Call("probe_observe", "actual-call", `{}`, time.Second); err == nil || tm.executionErr == nil {
				t.Fatal("audit persistence failure was silently treated as success")
			}
			if (probe.calls == 1) != failAfter {
				t.Fatalf("audit failed before dispatch but tool ran, or tool retried: %d", probe.calls)
			}
			reopened, err := OpenQAStore(dir)
			if err != nil {
				t.Fatal(err)
			}
			defer reopened.Close()
			if err := reopened.Recover(); err != nil {
				t.Fatal(err)
			}
			state, err := reopened.Snapshot("")
			if err != nil {
				t.Fatal(err)
			}
			if failAfter && (len(state.Receipts) != 1 || state.Receipts[0].Status != "uncertain") {
				t.Fatal("unconfirmed execution was lost or reported as successful")
			}
		})
	}
}

func TestQALearningReviewPublishAndMeasuredReuse(t *testing.T) {
	knowledgeDir, knowledge := testKnowledge(t)
	dir, s := testQAStore(t)
	plan := testQAPlan(t, s)
	if _, err := s.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	tm := newToolManager(newWorkspace(dir))
	tm.audit = s
	tm.AddTool("knowledge", knowledge)
	tm.AddTool("probe", &qaProbeTool{})
	if _, err := tm.Call("knowledge_search", "search", `{"project":"restaurant","query":"snapshot"}`, time.Second); err != nil {
		t.Fatal(err)
	}
	if _, err := tm.Call("probe_observe", "observe", `{}`, time.Second); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot(plan.ID)
	if err != nil || len(state.Sources) == 0 {
		t.Fatalf("actual retrieval source was not audited: %v", err)
	}
	source := state.Sources[0]
	use, err := s.Adopt(plan.ID, "A", source.ReceiptID, source.File, "fixture project/version match; revalidate actual value")
	if err != nil {
		t.Fatal(err)
	}
	duplicate, err := s.Adopt(plan.ID, "A", source.ReceiptID, source.File, "same source not counted twice")
	if err != nil || duplicate.ID != use.ID {
		t.Fatal("duplicate adoption inflated metrics")
	}
	if err := s.UseOutcome(use.ID, "helped", "too early"); err == nil {
		t.Fatal("reuse effect accepted before case result")
	}
	receipt := state.Receipts[0]
	if receipt.Tool != "probe_observe" || receipt.SHA256 == "" || receipt.Status != "success" {
		t.Fatal("receipt did not capture actual successful observation")
	}
	if err := s.Finish(plan.ID, "A", "passed", "quantity=2 matches expected in synthetic fixture only", []string{receipt.ID}); err != nil {
		t.Fatal(err)
	}
	if err := s.UseOutcome(use.ID, "helped", "applied version check; self-reported, no causal/time-saving claim"); err != nil {
		t.Fatal(err)
	}
	candidate, err := s.CreateCandidate(QACandidate{
		PlanID: plan.ID, CaseID: "A", Title: "回执经验", Phenomenon: "synthetic fixture quantity=2",
		Hypothesis: "cause not established", Procedure: "read fixture before asserting; 回执经验",
		Applicability: "synthetic fixture v1 only", Limitations: "not a device/business test; revalidate versions",
		Evidence: []string{receipt.ID}, State: "approved",
	})
	if err != nil || candidate.State != "proposed" {
		t.Fatalf("candidate failed or model granted itself approval: %+v %v", candidate, err)
	}
	pendingPreview, err := s.CandidatePreview(candidate.ID)
	if err != nil || !strings.Contains(pendingPreview, "Review pending or rejected") || strings.Contains(pendingPreview, "Human-reviewed reference") {
		t.Fatal("unreviewed candidate was described as already reviewed")
	}
	if _, err := s.CreateCandidate(candidate); err == nil {
		t.Fatal("duplicate candidate accepted without new evidence")
	}
	if _, err := s.PublishCandidate(candidate.ID, knowledgeDir, ""); err == nil {
		t.Fatal("unreviewed candidate was published")
	}
	if err := s.ReviewCandidate(candidate.ID, "approved", "verified receipt and fixture boundary; no production claim"); err != nil {
		t.Fatal(err)
	}
	content, err := s.CandidatePreview(candidate.ID)
	if err != nil {
		t.Fatal(err)
	}
	hash := fmt.Sprintf("%x", sha256.Sum256([]byte(content)))
	if _, err := s.PublishCandidate(candidate.ID, knowledgeDir, "stale-preview"); err == nil {
		t.Fatal("unconfirmed/stale publication preview accepted")
	}
	name, err := s.PublishCandidate(candidate.ID, knowledgeDir, hash)
	if err != nil {
		t.Fatal(err)
	}
	fileContent, err := os.ReadFile(filepath.Join(knowledgeDir, "restaurant", name))
	if err != nil || string(fileContent) != content || strings.Contains(content, `"quantity":2`) {
		t.Fatal("publication missing, changed preview, or exported raw tool output")
	}
	result, err := knowledge.Execute("search", "fresh-read", `{"project":"restaurant","query":"回执经验"}`, time.Second)
	if err != nil || !strings.Contains(result, name) {
		t.Fatalf("published knowledge was not discoverable on subsequent retrieval: %s %v", result, err)
	}
	if err := s.ReviewCandidate(candidate.ID, "rejected", "rewrite published history"); err == nil {
		t.Fatal("published review history was rewritten")
	}
	state, err = s.Snapshot(plan.ID)
	if err != nil || state.Metrics.Adoptions != 1 || state.Metrics.ReportedHelped != 1 ||
		state.Metrics.Candidates["published"] != 1 || state.Metrics.ToolCalls != 2 {
		t.Fatalf("incorrect measured reuse or duplicate counts: %+v %v", state.Metrics, err)
	}
	if err := os.WriteFile(filepath.Join(knowledgeDir, "restaurant", name), []byte("external edit"), 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := s.PublishCandidate(candidate.ID, knowledgeDir, hash); err == nil {
		t.Fatal("publication overwrote a conflicting external edit")
	}
}

func TestQAHostRestoresCheckpointAndMarksIncompleteTurn(t *testing.T) {
	var calls atomic.Int32
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		var request struct {
			Messages []struct {
				Role    string          `json:"role"`
				Content json.RawMessage `json:"content"`
			} `json:"messages"`
		}
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
			t.Error(err)
		}
		found := false
		for _, message := range request.Messages {
			found = found || (message.Role == "tool" && strings.Contains(string(message.Content), "submission outcome unknown"))
		}
		if !found {
			t.Error("model ran without the actual persisted recovery checkpoint")
		}
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, "data: {\"id\":\"qa-test\",\"object\":\"chat.completion.chunk\",\"model\":\"test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Checkpoint inspected, no side effects replayed.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
	}))
	defer model.Close()
	dir := t.TempDir()
	config := Config{Skills: t.TempDir(), Module: ModelConfig{BaseUrl: model.URL, Models: []string{"test"}, IsChatModel: true}}
	session := NewSession(dir, config, nil, nil)
	plan := testQAPlan(t, session.QA())
	if _, err := session.QA().Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	if err := session.QA().Checkpoint(plan.ID, "A", "submission outcome unknown; must observe before replay"); err != nil {
		t.Fatal(err)
	}
	if _, err := session.Post("inspect only", "test", nil); err != nil {
		t.Fatal(err)
	}
	state, err := session.QA().Snapshot(plan.ID)
	if err != nil || state.Cases[0].Status != "interrupted" {
		t.Fatal("model final reply without result left the case running or passed")
	}
	session.Close()
	session = ResumeSession(dir, config, nil, nil)
	defer session.Close()
	if _, err := session.Post("restore without copying old chat; inspect checkpoint only", "test", nil); err != nil {
		t.Fatal(err)
	}
	if calls.Load() != 2 {
		t.Fatal("unexpected model retries")
	}
}

func TestQAToolSchemasAndNoModelApproval(t *testing.T) {
	dir, s := testQAStore(t)
	tm := newToolManager(newWorkspace(dir))
	tm.audit = s
	tm.AddTool("qa", &QATool{store: s})
	for _, action := range []string{"qa_status", "qa_receipts"} {
		if _, err := tm.Call(action, action, `{}`, time.Second); err != nil {
			t.Fatalf("registered QA schema unusable: %v", err)
		}
	}
	if _, err := tm.Call("qa_receipts", "unknown-field", `{"limit":20}`, time.Second); err == nil ||
		!strings.Contains(err.Error(), "字段=[]") || !strings.Contains(err.Error(), "{}") {
		t.Fatal("invalid named arguments did not surface the actual empty-object contract")
	}
	for _, action := range []string{"qa_review", "qa_publish", "qa_approve"} {
		if _, err := tm.Call(action, action, `{}`, time.Second); err == nil {
			t.Fatal("model was granted a human approval/publication tool")
		}
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := tm.CallContext(ctx, "qa_status", "cancel", `{}`, time.Second); !errors.Is(err, context.Canceled) {
		t.Fatal("cancellation lost")
	}
	state, err := s.Snapshot("")
	if err != nil || state.Metrics.RejectedToolCalls != 4 || state.Metrics.ToolCalls != 0 {
		t.Fatalf("pre-dispatch refusals were omitted or counted as actual execution: %+v %v", state.Metrics, err)
	}
}

func TestQAToolRedactsDecodedJSONValues(t *testing.T) {
	_, s := testQAStore(t)
	secret := "private\"quoted\nvalue"
	tool := &QATool{store: s, redact: func(text string) string {
		return strings.ReplaceAll(text, secret, "${TEST_SECRET}")
	}}
	args, err := qaJSON(map[string]any{
		"project": "restaurant", "title": "test " + secret, "source": "fixture",
		"cases": []map[string]any{{"id": "A", "title": "test", "expected": secret, "dependencies": []string{}}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tool.Execute("plan", "redact", args, time.Second); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot("")
	if err != nil || strings.Contains(state.Plans[0].Title, secret) || state.Cases[0].Expected != "${TEST_SECRET}" {
		t.Fatal("escaped credentials were persisted or JSON was corrupted during redaction")
	}
}
