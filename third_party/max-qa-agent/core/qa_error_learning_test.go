package core

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

type errorLearningProbe struct {
	calls int
}

func TestErrorLearningCuratedPublicationIsRetrievedLater(t *testing.T) {
	dir, knowledge := testKnowledge(t)
	_, ledger := testQAStore(t)
	ledger.SetProject("restaurant")
	plan := testQAPlan(t, ledger)
	if _, err := ledger.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	receipt, err := ledger.StartReceipt("probe_observe", "fixture-error")
	if err != nil {
		t.Fatal(err)
	}
	if err := ledger.EndReceipt(receipt, "", errors.New("STALE_SNAPSHOT fixture"), false); err != nil {
		t.Fatal(err)
	}
	if err := ledger.Finish(plan.ID, "A", "blocked", "fixture stale; not resolved", []string{receipt.ID}); err != nil {
		t.Fatal(err)
	}
	candidate := discoveryProposal("restaurant", receipt.ID)
	candidate.PlanID, candidate.CaseID = plan.ID, "A"
	candidate.Title = "STALE_SNAPSHOT fixture"
	candidate.Phenomenon = "Synthetic probe returned STALE_SNAPSHOT."
	candidate.Procedure = "Observe a fresh snapshot; no fix has been verified."
	saved, err := ledger.CreateCandidate(candidate)
	if err != nil || saved.Kind != "error" {
		t.Fatalf("error candidate not curated: %+v %v", saved, err)
	}
	if err := ledger.ReviewCandidate(saved.ID, "approved", "reviewed synthetic fixture only"); err != nil {
		t.Fatal(err)
	}
	preview, err := ledger.CandidatePreview(saved.ID)
	if err != nil {
		t.Fatal(err)
	}
	name, err := ledger.PublishCandidate(saved.ID, dir, fmt.Sprintf("%x", sha256.Sum256([]byte(preview))))
	if err != nil {
		t.Fatal(err)
	}
	tm := newToolManager(newWorkspace(t.TempDir()))
	tm.audit = ledger
	probe := &errorLearningProbe{}
	tm.AddTool("probe", probe)
	tm.AddTool("knowledge", knowledge)
	call := ToolCall{}
	call.ID, call.Function.Name, call.Function.Arguments = "later-error", "probe_observe", "{}"
	result := (&LoopPlugin{toolManager: tm}).OnToolCall(0, call)
	if probe.calls != 1 || !strings.Contains(result.result, name) || !strings.Contains(result.result, "no fix has been verified") {
		t.Fatalf("published error learning not reused: calls=%d result=%s", probe.calls, result.result)
	}
}

func (*errorLearningProbe) NameSpace() string { return "probe" }
func (*errorLearningProbe) Close()            {}
func (*errorLearningProbe) Functions() ([]ToolDescriptor, error) {
	return []ToolDescriptor{{Name: "observe", InputSchema: map[string]any{
		"type": "object", "properties": map[string]any{}, "additionalProperties": false,
	}}}, nil
}
func (p *errorLearningProbe) Execute(_, _, _ string, _ time.Duration) (string, error) {
	p.calls++
	return "", errors.New("STALE_SNAPSHOT private-details-do-not-search")
}

type trackedKnowledge struct {
	*KnowledgeTool
	queries []string
}

func (k *trackedKnowledge) Execute(action, callID, arguments string, timeout time.Duration) (string, error) {
	k.queries = append(k.queries, arguments)
	return k.KnowledgeTool.Execute(action, callID, arguments, timeout)
}

func (k *trackedKnowledge) ExecuteContext(ctx context.Context, action, callID, arguments string, timeout time.Duration) (string, error) {
	k.queries = append(k.queries, arguments)
	return k.KnowledgeTool.ExecuteContext(ctx, action, callID, arguments, timeout)
}

func TestErrorLearningSearchIsScopedBoundedAndAudited(t *testing.T) {
	dir, knowledge := testKnowledge(t)
	if err := os.WriteFile(filepath.Join(dir, "restaurant", "errors.md"),
		[]byte("# STALE_SNAPSHOT\nRe-observe; do not reuse old nodes.\n"), 0600); err != nil {
		t.Fatal(err)
	}
	_, ledger := testQAStore(t)
	ledger.SetProject("restaurant")
	tm := newToolManager(newWorkspace(t.TempDir()))
	tm.audit = ledger
	probe := &errorLearningProbe{}
	tracked := &trackedKnowledge{KnowledgeTool: knowledge}
	tm.AddTool("probe", probe)
	tm.AddTool("knowledge", tracked)
	loop := &LoopPlugin{toolManager: tm}
	call := ToolCall{}
	call.ID = "fixture"
	call.Function.Name = "probe_observe"
	call.Function.Arguments = "{}"
	result := loop.OnToolCall(0, call)
	if probe.calls != 1 || len(tracked.queries) != 1 ||
		!strings.Contains(result.result, "errors.md") || !strings.Contains(result.result, "不得自动重放") {
		t.Fatalf("error reference was not returned without replay: calls=%d searches=%d", probe.calls, len(tracked.queries))
	}
	var query map[string]string
	if err := json.Unmarshal([]byte(tracked.queries[0]), &query); err != nil ||
		query["project"] != "restaurant" || query["query"] != "STALE_SNAPSHOT" ||
		strings.Contains(tracked.queries[0], "private-details") {
		t.Fatalf("search scope leaked or incorrect: %v", err)
	}
	state, err := ledger.Snapshot("")
	if err != nil || len(state.Sources) != 1 || state.Sources[0].File != "errors.md" {
		t.Fatalf("retrieved source was not audited: %+v %v", state.Sources, err)
	}
	loop.OnToolCall(0, call)
	if len(tracked.queries) != 1 || probe.calls != 2 {
		t.Fatal("duplicate error caused another automatic knowledge search or tool replay")
	}
	tm.beginTurn()
	ledger.SetProject("")
	loop.OnToolCall(0, call)
	if len(tracked.queries) != 1 {
		t.Fatal("searched without an explicitly resolved project")
	}
}

func TestErrorLearningCapturesRejectedAndFailedWithoutPromoting(t *testing.T) {
	_, ledger := testQAStore(t)
	ledger.SetProject("restaurant")
	plan := testQAPlan(t, ledger)
	if _, err := ledger.Next(plan.ID); err != nil {
		t.Fatal(err)
	}
	tm := newToolManager(newWorkspace(t.TempDir()))
	tm.audit = ledger
	probe := &errorLearningProbe{}
	tm.AddTool("probe", probe)
	if _, err := tm.Call("missing_tool", "missing", "{}", time.Second); err == nil {
		t.Fatal("unknown namespace accepted")
	}
	if _, err := tm.Call("probe_observe", "bad", `{"unexpected":1}`, time.Second); err == nil {
		t.Fatal("bad arguments accepted")
	}
	if _, err := tm.Call("probe_observe", "failed", `{}`, time.Second); err == nil {
		t.Fatal("probe error lost")
	}
	state, err := ledger.Snapshot(plan.ID)
	if err != nil || probe.calls != 1 || state.Metrics.RejectedToolCalls != 2 ||
		len(state.Candidates) != 1 || state.Candidates[0].Kind != "error" ||
		len(state.Candidates[0].Evidence) != 3 || !state.Candidates[0].NeedsCuration {
		t.Fatalf("error capture failed: calls=%d metrics=%+v candidates=%+v err=%v",
			probe.calls, state.Metrics, state.Candidates, err)
	}
	for _, r := range state.Receipts {
		if r.Status == "error" && len(r.ErrorSHA256) != 64 {
			t.Fatal("actual error digest was not retained")
		}
	}
	if err := ledger.CaptureExecution(); err != nil {
		t.Fatal(err)
	}
	again, err := ledger.Snapshot(plan.ID)
	if err != nil || len(again.Candidates) != 1 || len(again.Candidates[0].Evidence) != 3 {
		t.Fatal("error backfill duplicated evidence")
	}
	if err := ledger.ReviewCandidate(again.Candidates[0].ID, "approved", "not verified"); err == nil {
		t.Fatal("raw errors became verified knowledge")
	}
}
