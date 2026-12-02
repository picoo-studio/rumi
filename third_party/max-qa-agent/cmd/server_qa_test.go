package main

import (
	"agent/core"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func testQAFixture(t *testing.T, s *sessionServer) (string, core.QACandidate) {
	t.Helper()
	root := t.TempDir()
	project := filepath.Join(root, "restaurant")
	if err := os.Mkdir(project, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(project, "project.json"),
		[]byte(`{"id":"restaurant","name":"Synthetic restaurant fixture","aliases":["餐饮"]}`), 0600); err != nil {
		t.Fatal(err)
	}
	s.config.Knowledge = root
	id := createTestSession(t, s)
	store := s.sessions[id].session.QA()
	plan, err := store.CreatePlan("restaurant", "合成台账验证（非业务测试）", "test fixture v1", []core.QACase{
		{ID: "A", Title: "核对合成观察值", Expected: "quantity=2"},
		{ID: "B", Title: "中断后核对副作用", Expected: "observe before replay", Dependencies: []string{"A"}},
		{ID: "C", Title: "独立未执行项", Expected: "independent case"},
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := store.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	r, err := store.StartReceipt("fixture_observe", "fixture-call")
	if err != nil {
		t.Fatal(err)
	}
	if err := store.EndReceipt(r, `{"quantity":2,"scope":"synthetic fixture only"}`, nil, false); err != nil {
		t.Fatal(err)
	}
	if err := store.Finish(plan.ID, "A", "passed", "synthetic quantity=2; not a business result", []string{r.ID}); err != nil {
		t.Fatal(err)
	}
	candidate, err := store.CreateCandidate(core.QACandidate{
		PlanID: plan.ID, CaseID: "A", Title: "合成经验候选", Phenomenon: "fixture quantity=2", Hypothesis: "cause not established",
		Procedure: "read before asserting", Applicability: "synthetic fixture v1", Limitations: "not verified on devices; no time-saving claim",
		Evidence: []string{r.ID},
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := store.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	if err := store.Checkpoint(plan.ID, "B", "提交结果未知；先观察，不重放"); err != nil {
		t.Fatal(err)
	}
	if err := store.Interrupt("synthetic stop fixture"); err != nil {
		t.Fatal(err)
	}
	return id, candidate
}

func TestServerQAReviewPublicationAndLocalMetrics(t *testing.T) {
	s := testServer(t, "")
	id, candidate := testQAFixture(t, s)
	base := "/api/sessions/" + id + "/qa"
	state := testAPI(t, s, "GET", base, "", 200)
	if !strings.Contains(state.Body.String(), "interrupted") || !strings.Contains(state.Body.String(), "提交结果未知") {
		t.Fatal("workbench did not expose persisted checkpoint and interrupted state")
	}
	review := fmt.Sprintf(`{"candidate_id":%q,"decision":"approved","note":"verified synthetic boundary; not a business result","confirmed":true}`, candidate.ID)
	testAPI(t, s, "POST", base+"/review", `{"confirmed":false}`, 400)
	testAPI(t, s, "POST", base+"/review", `{"confirmed":true,"extra":1}`, 400)
	entry := s.sessions[id]
	entry.gate.Lock()
	testAPI(t, s, "POST", base+"/review", review, 409)
	testAPI(t, s, "GET", base, "", 200)
	entry.gate.Unlock()
	testAPI(t, s, "POST", base+"/publish", fmt.Sprintf(`{"candidate_id":%q,"confirmed":true}`, candidate.ID), 409)
	testAPI(t, s, "POST", base+"/review", review, 200)
	testAPI(t, s, "POST", base+"/review", review, 409)
	testAPI(t, s, "POST", base+"/publish", fmt.Sprintf(`{"candidate_id":%q,"sha256":"stale","confirmed":true}`, candidate.ID), 409)
	var preview struct {
		Content string `json:"content"`
		SHA256  string `json:"sha256"`
	}
	response := testAPI(t, s, "GET", base+"/candidates/"+candidate.ID+"/preview", "", 200)
	if err := json.Unmarshal(response.Body.Bytes(), &preview); err != nil {
		t.Fatal(err)
	}
	if preview.SHA256 != fmt.Sprintf("%x", sha256.Sum256([]byte(preview.Content))) {
		t.Fatal("publication confirmation did not bind the exact current preview")
	}
	published := testAPI(t, s, "POST", base+"/publish",
		fmt.Sprintf(`{"candidate_id":%q,"sha256":%q,"confirmed":true}`, candidate.ID, preview.SHA256), 200)
	var result struct{ File string }
	if err := json.Unmarshal(published.Body.Bytes(), &result); err != nil {
		t.Fatal(err)
	}
	content, err := os.ReadFile(filepath.Join(s.config.Knowledge, candidate.Project, result.File))
	if err != nil || string(content) != preview.Content {
		t.Fatal("human confirmation did not persist the previewed knowledge")
	}
	testAPI(t, s, "POST", "/api/sessions/"+id+"/close", "", 200)
	metrics := testAPI(t, s, "GET", "/api/qa/metrics", "", 200)
	var stats struct {
		Sessions int            `json:"sessions"`
		Metrics  core.QAMetrics `json:"metrics"`
	}
	if err := json.Unmarshal(metrics.Body.Bytes(), &stats); err != nil ||
		stats.Metrics.Cases["passed"] != 1 || stats.Metrics.Cases["interrupted"] != 1 ||
		stats.Metrics.Candidates["published"] != 1 || stats.Sessions != 1 {
		t.Fatalf("closed-session metrics missing or fabricated: %s %v", metrics.Body.String(), err)
	}
	testAPI(t, s, "POST", "/api/sessions/"+id+"/resume", "", 200)
	testAPI(t, s, "GET", base, "", 200)
}

func testQAExploration(t *testing.T, store *core.QAStore) core.QACandidate {
	t.Helper()
	store.SetProject("restaurant")
	cursor, err := store.ReceiptCursor()
	if err != nil {
		t.Fatal(err)
	}
	r, err := store.StartReceipt("fixture_observe", "exploration-fixture")
	if err != nil {
		t.Fatal(err)
	}
	if err := store.EndReceipt(r, `{"scope":"synthetic fixture only"}`, nil, false); err != nil {
		t.Fatal(err)
	}
	if err := store.CaptureExploration(cursor); err != nil {
		t.Fatal(err)
	}
	state, err := store.Snapshot("")
	if err != nil {
		t.Fatal(err)
	}
	for _, c := range state.Candidates {
		if c.NeedsCuration {
			return c
		}
	}
	t.Fatal("automatic exploration draft missing")
	return core.QACandidate{}
}

func TestServerQAExplorationCurationGate(t *testing.T) {
	s := testServer(t, "")
	id, _ := testQAFixture(t, s)
	store := s.sessions[id].session.QA()
	draft := testQAExploration(t, store)
	base := "/api/sessions/" + id + "/qa"
	response := testAPI(t, s, "GET", base+"/candidates/"+draft.ID+"/preview", "", 200)
	if !strings.Contains(response.Body.String(), "UNCURATED") {
		t.Fatal("raw index was not identified in the exact preview")
	}
	review := fmt.Sprintf(`{"candidate_id":%q,"decision":"approved","note":"check actual fixture","confirmed":true}`, draft.ID)
	testAPI(t, s, "POST", base+"/review", review, 409)
	testAPI(t, s, "POST", base+"/publish", fmt.Sprintf(`{"candidate_id":%q,"confirmed":true}`, draft.ID), 409)
	curated, err := store.CreateDiscovery(draft.ID, core.QACandidate{
		Project: draft.Project, Title: "合成探索（非设备测试）", Phenomenon: "synthetic fixture only",
		Procedure: "read fixture before asserting", Applicability: "fixture v1",
		Limitations: "no business validation", Evidence: draft.Evidence,
	})
	if err != nil || curated.NeedsCuration || curated.PlanID != "" {
		t.Fatalf("non-case refinement failed: %+v %v", curated, err)
	}
	testAPI(t, s, "POST", base+"/review", review, 200)
}

func TestQABrowserIntegration(t *testing.T) {
	if os.Getenv("QA_BROWSER_TEST") != "1" {
		t.Skip("set QA_BROWSER_TEST=1 for the isolated interactive workbench fixture")
	}
	s := testServer(t, "")
	id, _ := testQAFixture(t, s)
	testQAExploration(t, s.sessions[id].session.QA())
	done := make(chan struct{})
	var once sync.Once
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/__qa_test/close" && r.Method == "POST" {
			once.Do(func() { close(done) })
			w.WriteHeader(http.StatusNoContent)
			return
		}
		s.ServeHTTP(w, r)
	}))
	defer server.Close()
	fmt.Printf("QA_BROWSER_URL=%s/workspace?session=%s\n", server.URL, id)
	select {
	case <-done:
	case <-time.After(5 * time.Minute):
		t.Fatal("interactive browser validation timed out")
	}
}
