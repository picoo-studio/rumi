package core

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestAutomaticReviewReportsProgressAndRetainsOnTimeout(t *testing.T) {
	knowledge, _ := testKnowledge(t)
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		w.(http.Flusher).Flush()
		<-r.Context().Done()
	}))
	defer model.Close()
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Knowledge: knowledge, AutoReviewKnowledge: true,
		Module: ModelConfig{BaseUrl: model.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, nil, nil)
	defer session.Close()
	session.qa.SetProject("restaurant")
	receipt, err := session.qa.StartReceipt("probe_check", "call-1")
	if err != nil {
		t.Fatal(err)
	}
	if err := session.qa.EndReceipt(receipt, "fixture output", nil, false); err != nil {
		t.Fatal(err)
	}
	pair := historyPair(t, 1, "fixture output")
	pair[0].Message.OfAssistant.ToolCalls[0].OfFunction.Function.Name = "probe_check"
	for _, entry := range pair {
		entry.ID = session.contextData.MessageIndex()
		session.before(entry)
	}
	if err := session.qa.CaptureExploration(0); err != nil {
		t.Fatal(err)
	}
	var progress strings.Builder
	start := time.Now()
	err = session.runAutomaticReview(context.Background(), "test-model", 0, func(chunk ModelChunk) {
		for _, choice := range chunk.Choices {
			progress.WriteString(choice.Delta.Content)
		}
	}, 150*time.Millisecond)
	if err != nil || time.Since(start) > 3*time.Second {
		t.Fatalf("review timeout blocked the completed task: %v", err)
	}
	if !strings.Contains(progress.String(), "正在自动评审") || !strings.Contains(progress.String(), "第 1/1 条") {
		t.Fatal("automatic review progress was not streamed")
	}
	state, err := session.qa.Snapshot("")
	if err != nil || len(state.Candidates) != 1 || state.Candidates[0].State != "proposed" {
		t.Fatalf("timed-out candidate was not retained: %v", err)
	}
	history := session.HistoryMessage()
	last := history[len(history)-1]
	if last.Message.OfAssistant == nil || !strings.Contains(last.Message.OfAssistant.Content.OfString.Value, "时间上限") {
		t.Fatal("automatic review timeout was not recorded")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if err := session.runAutomaticReview(ctx, "test-model", 0, nil, time.Second); !errors.Is(err, context.Canceled) {
		t.Fatalf("user cancellation was hidden: %v", err)
	}
}
