package core

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestQAAISelfReviewRequiresOriginalEvidenceAndLabelsPublication(t *testing.T) {
	dir, s := testQAStore(t)
	knowledgeDir, knowledge := testKnowledge(t)
	if err := os.Rename(filepath.Join(knowledgeDir, "restaurant"), filepath.Join(knowledgeDir, "renamed")); err != nil {
		t.Fatal(err)
	}
	history, err := sql.Open("sqlite", filepath.Join(dir, "context.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer history.Close()
	if _, err := history.Exec(TABLE_CREATE); err != nil {
		t.Fatal(err)
	}
	s.SetProject("restaurant")
	plan := testQAPlan(t, s)
	if _, err := s.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	r := testQAReceipt(t, s, "probe_observe")
	message, _ := json.Marshal(map[string]string{"role": "tool", "content": `{"quantity":2}`, "tool_call_id": r.CallID})
	call, _ := json.Marshal(map[string]any{"role": "assistant", "tool_calls": []any{map[string]any{
		"id": r.CallID, "type": "function", "function": map[string]string{"name": r.Tool, "arguments": "{}"},
	}}})
	if _, err := history.Exec("INSERT INTO history(id,role,message) VALUES (0,'assistant',?)", string(call)); err != nil {
		t.Fatal(err)
	}
	if _, err := history.Exec("INSERT INTO history(id,role,message) VALUES (1,'tool',?)", string(message)); err != nil {
		t.Fatal(err)
	}
	if err := s.Finish(plan.ID, "A", "blocked", "fixture only", []string{r.ID}); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot(plan.ID)
	if err != nil {
		t.Fatal(err)
	}
	q := &QATool{store: s, autoReview: true, knowledgePath: knowledgeDir, historyDB: func() *sql.DB { return history }}
	if _, err := q.reviewEvidence(state.Candidates[0].ID); err != nil {
		t.Fatalf("raw index evidence unavailable for curation: %v", err)
	}
	if _, err := q.autoPublish(state.Candidates[0].ID, "raw evidence"); err == nil {
		t.Fatal("uncurated index could be published")
	}
	candidate := discoveryProposal("restaurant", state.Candidates[0].Evidence...)
	candidate.PlanID, candidate.CaseID = plan.ID, "A"
	curated, err := s.CreateCandidate(candidate)
	if err != nil {
		t.Fatal(err)
	}
	reviewArgs := fmt.Sprintf(`{"candidate_id":%q}`, curated.ID)
	publishArgs := fmt.Sprintf(`{"candidate_id":%q,"note":"Fixture evidence checked; applicable to synthetic v1 only."}`, curated.ID)
	if _, err := q.Execute("auto_publish", "no-evidence", publishArgs, time.Second); err == nil {
		t.Fatal("publication without inspecting original evidence was allowed")
	}
	output, err := q.Execute("review_evidence", "read", reviewArgs, time.Second)
	if err != nil || !strings.Contains(output, `quantity`) {
		t.Fatalf("original evidence not available to reviewer: %v", err)
	}
	q.knowledgePath = filepath.Join(dir, "missing")
	if _, err := q.Execute("auto_publish", "failed", publishArgs, time.Second); err == nil || !strings.Contains(err.Error(), "review saved") {
		t.Fatalf("publication failure was not surfaced: %v", err)
	}
	q.knowledgePath = knowledgeDir
	if _, err := q.Execute("auto_publish", "retry-without-evidence", publishArgs, time.Second); err == nil {
		t.Fatal("retry without rereading evidence was allowed")
	}
	if _, err := q.Execute("review_evidence", "reread", reviewArgs, time.Second); err != nil {
		t.Fatalf("could not reread evidence for approved candidate: %v", err)
	}
	result, err := q.Execute("auto_publish", "publish", publishArgs, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	var published struct {
		File     string `json:"published_file"`
		Reviewer string `json:"reviewer"`
	}
	if err := json.Unmarshal([]byte(result), &published); err != nil || published.Reviewer != "ai" {
		t.Fatalf("missing AI provenance: %s %v", result, err)
	}
	data, err := os.ReadFile(filepath.Join(knowledgeDir, "renamed", published.File))
	if err != nil || !strings.Contains(string(data), "AI self-reviewed") || strings.Contains(string(data), "Human-reviewed") {
		t.Fatalf("published knowledge misrepresents review: %v", err)
	}
	hits, err := knowledge.Execute("search", "search", `{"project":"restaurant","query":"商品页面探索"}`, time.Second)
	if err != nil || !strings.Contains(hits, published.File) {
		t.Fatalf("published knowledge not retrievable: %s %v", hits, err)
	}
	if _, err := q.Execute("auto_publish", "duplicate", publishArgs, time.Second); err == nil {
		t.Fatal("repeat publication succeeded")
	}
}

func TestQAAISelfReviewFailsClosedForMissingOrChangedEvidence(t *testing.T) {
	dir, s := testQAStore(t)
	knowledgeDir, _ := testKnowledge(t)
	history, err := sql.Open("sqlite", filepath.Join(dir, "context.db"))
	if err != nil {
		t.Fatal(err)
	}

	defer history.Close()
	if _, err := history.Exec(TABLE_CREATE); err != nil {
		t.Fatal(err)
	}
	s.SetProject("restaurant")
	plan := testQAPlan(t, s)
	if _, err := s.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	r := testQAReceipt(t, s, "probe_observe")
	if err := s.Finish(plan.ID, "A", "blocked", "fixture", []string{r.ID}); err != nil {
		t.Fatal(err)
	}
	state, _ := s.Snapshot(plan.ID)
	candidate := discoveryProposal("restaurant", state.Candidates[0].Evidence...)
	candidate.PlanID, candidate.CaseID = plan.ID, "A"
	curated, err := s.CreateCandidate(candidate)
	if err != nil {
		t.Fatal(err)
	}
	q := &QATool{store: s, autoReview: true, knowledgePath: knowledgeDir, historyDB: func() *sql.DB { return history }}
	args := fmt.Sprintf(`{"candidate_id":%q}`, curated.ID)
	if _, err := q.Execute("review_evidence", "missing", args, time.Second); err == nil {
		t.Fatal("missing original evidence accepted")
	}
	message, _ := json.Marshal(map[string]string{"role": "tool", "content": "tampered", "tool_call_id": r.CallID})
	call, _ := json.Marshal(map[string]any{"role": "assistant", "tool_calls": []any{map[string]any{
		"id": r.CallID, "type": "function", "function": map[string]string{"name": r.Tool, "arguments": "{}"},
	}}})
	if _, err := history.Exec("INSERT INTO history(id,role,message) VALUES (0,'assistant',?)", string(call)); err != nil {
		t.Fatal(err)
	}
	if _, err := history.Exec("INSERT INTO history(id,role,message) VALUES (1,'tool',?)", string(message)); err != nil {
		t.Fatal(err)
	}
	if _, err := q.Execute("review_evidence", "changed", args, time.Second); err == nil {
		t.Fatal("changed original evidence accepted")
	}
	s.SetProject("retail")
	if _, err := q.Execute("review_evidence", "scope", args, time.Second); err == nil {
		t.Fatal("cross-project review accepted")
	}
	q.autoReview = false
	if _, err := q.Execute("review_evidence", "disabled", args, time.Second); err == nil {
		t.Fatal("disabled AI review accepted")
	}
}

func TestQAAIReviewRestoresPathForHashOnlyAndRejectsWithEvidence(t *testing.T) {
	dir, s := testQAStore(t)
	knowledgeDir, _ := testKnowledge(t)
	history, err := sql.Open("sqlite", filepath.Join(dir, "context.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer history.Close()
	if _, err := history.Exec(TABLE_CREATE); err != nil {
		t.Fatal(err)
	}
	s.SetProject("restaurant")
	plan := testQAPlan(t, s)
	if _, err := s.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	receipt, err := s.StartReceipt("probe_observe", "path-call")
	if err != nil {
		t.Fatal(err)
	}
	raw := fmt.Sprintf(`{"file":%q}`, filepath.Join(dir, "capture.png"))
	if err := s.EndReceipt(receipt, raw, nil, false); err != nil {
		t.Fatal(err)
	}
	call, _ := json.Marshal(map[string]any{"role": "assistant", "tool_calls": []any{map[string]any{
		"id": receipt.CallID, "type": "function", "function": map[string]string{"name": receipt.Tool, "arguments": "{}"},
	}}})
	message, _ := json.Marshal(map[string]string{"role": "tool", "content": `{"file":"${SESSION_DIR}/capture.png"}`, "tool_call_id": receipt.CallID})
	if _, err := history.Exec("INSERT INTO history(id,role,message) VALUES (0,'assistant',?),(1,'tool',?)", string(call), string(message)); err != nil {
		t.Fatal(err)
	}
	if err := s.Finish(plan.ID, "A", "blocked", "fixture only", []string{receipt.ID}); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot(plan.ID)
	if err != nil || len(state.Candidates) != 1 {
		t.Fatalf("missing evidence index: %v", err)
	}
	id := state.Candidates[0].ID
	q := &QATool{store: s, autoReview: true, knowledgePath: knowledgeDir, historyDB: func() *sql.DB { return history }}
	if _, err := q.autoReject(id, "duplicate fixture"); err == nil {
		t.Fatal("rejection without inspecting evidence was allowed")
	}
	q.restoreEvidencePaths = func(text string) string { return strings.ReplaceAll(text, SESSION_DIR, dir+"-wrong") }
	if _, err := q.reviewEvidence(id); err == nil {
		t.Fatal("incorrect reconstruction passed the original hash")
	}
	q.restoreEvidencePaths = func(text string) string { return strings.ReplaceAll(text, SESSION_DIR, dir) }
	evidence, err := q.reviewEvidence(id)
	if err != nil {
		t.Fatal(err)
	}
	encoded, err := json.Marshal(evidence)
	if err != nil || strings.Contains(string(encoded), dir) || !strings.Contains(string(encoded), SESSION_DIR) {
		t.Fatalf("reconstructed path was exposed: %v", err)
	}
	if _, err := q.autoReject(id, "Duplicate of an existing documented fixture."); err != nil {
		t.Fatal(err)
	}
	state, err = s.Snapshot(plan.ID)
	if err != nil || state.Candidates[0].State != "rejected" || state.Candidates[0].Reviewer != "ai" {
		t.Fatalf("AI rejection was not persisted with attribution: %v", err)
	}
	if _, err := q.autoReject(id, "duplicate fixture"); err == nil {
		t.Fatal("repeated rejection was allowed")
	}
}

func TestQAAISelfReviewDetectsCandidateChange(t *testing.T) {
	dir, s := testQAStore(t)
	knowledgeDir, _ := testKnowledge(t)
	history, err := sql.Open("sqlite", filepath.Join(dir, "context.db"))
	if err != nil {
		t.Fatal(err)
	}

	defer history.Close()
	if _, err := history.Exec(TABLE_CREATE); err != nil {
		t.Fatal(err)
	}
	s.SetProject("restaurant")
	plan := testQAPlan(t, s)
	if _, err := s.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	r := testQAReceipt(t, s, "probe_observe")
	call, _ := json.Marshal(map[string]any{"role": "assistant", "tool_calls": []any{map[string]any{
		"id": r.CallID, "type": "function", "function": map[string]string{"name": r.Tool, "arguments": "{}"},
	}}})
	message, _ := json.Marshal(map[string]string{"role": "tool", "content": `{"quantity":2}`, "tool_call_id": r.CallID})
	if _, err := history.Exec("INSERT INTO history(id,role,message) VALUES (0,'assistant',?),(1,'tool',?)", string(call), string(message)); err != nil {
		t.Fatal(err)
	}
	if err := s.Finish(plan.ID, "A", "blocked", "fixture", []string{r.ID}); err != nil {
		t.Fatal(err)
	}
	state, err := s.Snapshot(plan.ID)
	if err != nil {
		t.Fatal(err)
	}
	candidate := discoveryProposal("restaurant", state.Candidates[0].Evidence...)
	candidate.PlanID, candidate.CaseID = plan.ID, "A"
	curated, err := s.CreateCandidate(candidate)
	if err != nil {
		t.Fatal(err)
	}
	q := &QATool{store: s, autoReview: true, knowledgePath: knowledgeDir, historyDB: func() *sql.DB { return history }}
	if _, err := q.reviewEvidence(curated.ID); err != nil {
		t.Fatal(err)
	}
	if err := s.ReviewCandidate(curated.ID, "rejected", "human rejected"); err != nil {
		t.Fatal(err)
	}
	if _, err := q.autoPublish(curated.ID, "fixture"); err == nil {
		t.Fatal("AI publication ignored a later human decision")
	}
}

func TestQAAISelfReviewQueuePaginatesPastChangedAndOtherProjectCandidates(t *testing.T) {
	_, s := testQAStore(t)
	s.SetProject("restaurant")
	err := s.transaction(func(tx *sql.Tx) error {
		for i := 0; i < 12; i++ {
			c := QACandidate{ID: fmt.Sprintf("candidate-%02d", i), Project: "restaurant", State: "proposed", NeedsCuration: i == 0}
			if err := qaPut(tx, "qa_candidates", c.ID, c); err != nil {
				return err
			}

		}
		return qaPut(tx, "qa_candidates", "other", QACandidate{ID: "other", Project: "other", State: "proposed"})
	})
	if err != nil {
		t.Fatal(err)
	}
	q := &QATool{store: s, autoReview: true, knowledgePath: "fixture"}
	first, err := q.reviewQueue(0)
	if err != nil {
		t.Fatal(err)
	}
	page := first.(map[string]any)
	items := page["candidates"].([]QACandidate)
	cursor := page["next_cursor"].(int64)
	if len(items) != 10 || cursor == 0 || !items[0].NeedsCuration {
		t.Fatalf("unexpected first page: %v", page)
	}
	if err := s.transaction(func(tx *sql.Tx) error {
		items[0].State = "published"
		return qaPut(tx, "qa_candidates", items[0].ID, items[0])
	}); err != nil {
		t.Fatal(err)
	}
	second, err := q.reviewQueue(-1)
	if err != nil {
		t.Fatal(err)
	}
	page = second.(map[string]any)
	items = page["candidates"].([]QACandidate)
	if len(items) != 2 || items[0].ID != "candidate-10" || page["next_cursor"].(int64) != 0 {
		t.Fatalf("unexpected second page: %v", page)
	}
}
