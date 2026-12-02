package core

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"
)

func TestQAAutomaticQueueAdvancesByInspectedPage(t *testing.T) {
	_, s := testQAStore(t)
	s.SetProject("restaurant")
	err := s.transaction(func(tx *sql.Tx) error {
		for i := 0; i < 10; i++ {
			c := QACandidate{ID: fmt.Sprintf("candidate-%02d", i), Project: "restaurant", State: "proposed"}
			if err := qaPut(tx, "qa_candidates", c.ID, c); err != nil {
				return err
			}
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	q := &QATool{store: s, autoReview: true, knowledgePath: "fixture"}
	for _, expected := range []string{"candidate-00", "candidate-05", "candidate-00"} {
		page, err := q.reviewQueueLimit(-1, 5)
		if err != nil {
			t.Fatal(err)
		}
		items := page.(map[string]any)["candidates"].([]QACandidate)
		if len(items) != 5 || items[0].ID != expected {
			t.Fatalf("unexpected page: got %v, want first %s", items, expected)
		}
	}
}

func TestAutomaticLearningSupportsResponsesAPIWithoutTools(t *testing.T) {
	knowledgeDir, _ := testKnowledge(t)
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var request struct {
			Tools []json.RawMessage `json:"tools"`
		}
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
			t.Error(err)
			return
		}
		if len(request.Tools) != 0 {
			t.Error("automatic reviewer was given tool access")
		}
		text := `{"decision":"retain","note":"Fixture evidence insufficient."}`
		event, _ := json.Marshal(map[string]any{
			"type": "response.completed",
			"response": map[string]any{
				"id": "response", "object": "response", "status": "completed", "model": "test-model",
				"output": []any{map[string]any{
					"id": "message", "type": "message", "role": "assistant", "status": "completed",
					"content": []any{map[string]any{"type": "output_text", "text": text}},
				}},
			},
		})
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprintf(w, "event: response.completed\ndata: %s\n\n", event)
	}))
	defer model.Close()
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Knowledge: knowledgeDir, AutoReviewKnowledge: true,
		Module: ModelConfig{BaseUrl: model.URL, Models: []string{"test-model"}},
	}, nil, nil)
	defer session.Close()
	q := session.toolManager.tools["qa"].(*QATool)
	decision, err := session.automaticLearningModel(context.Background(), "test-model", "fixture", "evidence", q)
	if err != nil || decision.Decision != "retain" {
		t.Fatalf("Responses API review failed: decision=%q error=%v", decision.Decision, err)
	}
}
