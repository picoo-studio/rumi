package core

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestAutomaticLearningRetainsMismatchedEvidenceWithoutModelCall(t *testing.T) {
	knowledgeDir, _ := testKnowledge(t)
	requests := 0
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests++
		http.Error(w, "unexpected model request", http.StatusBadRequest)
	}))
	defer model.Close()
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Knowledge: knowledgeDir, AutoReviewKnowledge: true,
		Module: ModelConfig{BaseUrl: model.URL, Models: []string{"test-model"}, IsChatModel: true},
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
	pair := historyPair(t, 1, "tampered output")
	pair[0].Message.OfAssistant.ToolCalls[0].OfFunction.Function.Name = "probe_check"
	for _, entry := range pair {
		entry.ID = session.contextData.MessageIndex()
		session.before(entry)
	}
	if err := session.qa.CaptureExploration(0); err != nil {
		t.Fatal(err)
	}
	if err := session.autoReviewTurn(context.Background(), "test-model", 0, nil); err != nil {
		t.Fatal(err)
	}
	state, err := session.qa.Snapshot("")
	if err != nil || len(state.Candidates) != 1 || state.Candidates[0].State != "proposed" || requests != 0 {
		t.Fatalf("mismatched evidence was used: requests=%d error=%v", requests, err)
	}
	history := session.HistoryMessage()
	last := history[len(history)-1]
	if last.Message.OfAssistant == nil || !strings.Contains(last.Message.OfAssistant.Content.OfString.Value, "原始证据核验失败") {
		t.Fatal("evidence failure was not reported")
	}
}
