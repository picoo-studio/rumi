package core

import (
	"context"
	"errors"
	"strings"
	"testing"
)

func TestAutomaticReviewVerifiesErrorAndOutputIndependently(t *testing.T) {
	knowledge, _ := testKnowledge(t)
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Knowledge: knowledge, AutoReviewKnowledge: true,
	}, nil, nil)
	defer session.Close()
	session.qa.SetProject("restaurant")
	receipt, err := session.qa.StartReceipt("probe_check", "call-1")
	if err != nil {
		t.Fatal(err)
	}

	if err := session.qa.EndReceipt(receipt, "fixture output", errors.New("first line\nsecond line"), false); err != nil {
		t.Fatal(err)
	}
	pair := historyPair(t, 1, "error: first line\nsecond line\nfixture output")
	pair[0].Message.OfAssistant.ToolCalls[0].OfFunction.Function.Name = "probe_check"
	for _, entry := range pair {
		entry.ID = session.contextData.MessageIndex()
		session.before(entry)
	}
	if err := session.qa.CaptureExploration(0); err != nil {
		t.Fatal(err)
	}
	state, err := session.qa.Snapshot("")
	if err != nil || len(state.Candidates) != 1 {
		t.Fatalf("capture failed: %v", err)
	}
	q := session.toolManager.tools["qa"].(*QATool)
	if _, err := q.reviewEvidence(state.Candidates[0].ID); err != nil {
		t.Fatalf("valid error and output rejected: %v", err)
	}
	if _, err := session.contextPlugin.db.Exec(`UPDATE history SET message=json_set(message,'$.content',?) WHERE role='tool'`,
		"error: first line\nsecond line\ntampered output"); err != nil {
		t.Fatal(err)
	}
	if _, err := q.reviewEvidence(state.Candidates[0].ID); err == nil {
		t.Fatal("altered command output was accepted")
	}
}

func TestAutomaticReviewReportsOversizedEvidenceBeforeHashMismatch(t *testing.T) {
	knowledge, _ := testKnowledge(t)
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Knowledge: knowledge, AutoReviewKnowledge: true,
	}, nil, nil)
	defer session.Close()
	session.qa.SetProject("restaurant")
	receipt, err := session.qa.StartReceipt("probe_check", "call-1")
	if err != nil {
		t.Fatal(err)
	}
	if err := session.qa.EndReceipt(receipt, "original output", nil, false); err != nil {
		t.Fatal(err)
	}
	pair := historyPair(t, 1, strings.Repeat("large", 4000))
	pair[0].Message.OfAssistant.ToolCalls[0].OfFunction.Function.Name = "probe_check"
	for _, entry := range pair {
		entry.ID = session.contextData.MessageIndex()
		session.before(entry)
	}
	if err := session.qa.CaptureExploration(0); err != nil {
		t.Fatal(err)
	}
	state, err := session.qa.Snapshot("")
	if err != nil || len(state.Candidates) != 1 {
		t.Fatalf("capture failed: %v", err)
	}
	if err := session.autoReviewTurn(context.Background(), "test-model", 0, nil); err != nil {
		t.Fatal(err)
	}
	history := session.HistoryMessage()
	last := history[len(history)-1]
	if last.Message.OfAssistant == nil ||
		!strings.Contains(last.Message.OfAssistant.Content.OfString.Value, "exceeds AI review limit") {
		t.Fatal("oversized evidence was not reported accurately")
	}
}
