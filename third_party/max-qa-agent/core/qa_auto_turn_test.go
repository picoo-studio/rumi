package core

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestAutomaticLearningRunsAfterExplorationAndPreservesEvidence(t *testing.T) {
	for _, mode := range []string{"publish", "retain", "invalid", "tool", "disabled"} {
		t.Run(mode, func(t *testing.T) {
			knowledgeDir, _ := testKnowledge(t)
			requests := 0
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests++
				var request struct {
					Tools []json.RawMessage `json:"tools"`
				}

				if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
					t.Error(err)
					return
				}
				delta := map[string]any{"role": "assistant", "content": "fixture completed"}
				finish := "stop"
				if requests == 1 {
					delta = map[string]any{"role": "assistant", "tool_calls": []any{map[string]any{
						"index": 0, "id": "actual-probe", "type": "function",
						"function": map[string]any{"name": "probe_check", "arguments": "{}"},
					}}}
					finish = "tool_calls"
				} else if requests >= 3 {
					if len(request.Tools) != 0 {
						t.Error("automatic reviewer was given tool access")
					}
					decision := automaticLearningDecision{
						Decision: "curate", Note: "Fixture evidence checked.",
						Title: "synthetic fixture mock-sensitive-value synthetic-credential", Phenomenon: "The fixture returned observed-ready.",
						Hypothesis: "Cause unknown.", Procedure: "Read the fixture.",
						Applicability: "Synthetic fixture only.", Limitations: "No device or business assertion.",
					}
					if mode == "retain" {
						decision.Decision = "retain"
					} else if requests == 4 {
						decision.Decision = "publish"
					}
					text, _ := json.Marshal(decision)
					if mode == "invalid" {
						text = []byte("not JSON")
					}
					delta["content"] = string(text)
					if mode == "tool" {
						delta = map[string]any{"role": "assistant", "tool_calls": []any{map[string]any{
							"index": 0, "id": "replay-attempt", "type": "function",
							"function": map[string]any{"name": "probe_check", "arguments": "{}"},
						}}}
						finish = "tool_calls"
					}
				}

				chunk, _ := json.Marshal(map[string]any{
					"id": "response", "object": "chat.completion.chunk", "model": "test-model",
					"choices": []any{map[string]any{"index": 0, "delta": delta, "finish_reason": finish}},
				})
				w.Header().Set("Content-Type", "text/event-stream")
				fmt.Fprintf(w, "data: %s\n\ndata: [DONE]\n\n", chunk)
			}))
			defer server.Close()
			probe := &sessionProbeTool{}
			session := NewSession(t.TempDir(), Config{
				Skills: t.TempDir(), Knowledge: knowledgeDir, AutoReviewKnowledge: mode != "disabled",
				Module: ModelConfig{BaseUrl: server.URL, ApiKey: "synthetic-credential", Models: []string{"test-model"}, IsChatModel: true},
			}, func(tm *ToolManager, _ *PluginManager) { tm.AddTool(probe.NameSpace(), probe) }, map[string]string{"PRIVATE": "mock-sensitive-value"})
			defer session.Close()
			_, err := session.Post("restaurant fixture", "test-model", nil)
			if err != nil {
				t.Fatalf("unexpected result: %v", err)
			}
			if mode == "invalid" || mode == "tool" {
				history := session.HistoryMessage()
				last := history[len(history)-1]
				if last.Message.OfAssistant == nil || !strings.Contains(last.Message.OfAssistant.Content.OfString.Value, "自动评审未完成") {
					t.Fatal("review failure was hidden")
				}
			}
			if probe.calls.Load() != 1 {
				t.Fatalf("device-like tool was replayed %d times", probe.calls.Load())
			}
			state, err := session.QA().Snapshot("")
			if err != nil || len(state.Candidates) != 1 {
				t.Fatalf("candidate not captured: %v", err)
			}
			candidate := state.Candidates[0]
			if mode == "publish" {
				if requests != 4 || candidate.State != "published" || candidate.Reviewer != "ai" || candidate.NeedsCuration {
					t.Fatalf("automatic publication not completed: requests=%d state=%s", requests, candidate.State)
				}
				data, err := os.ReadFile(filepath.Join(knowledgeDir, "restaurant", candidate.PublishedFile))
				if err != nil {
					t.Fatalf("knowledge file missing: %v", err)
				}
				if strings.Contains(string(data), "synthetic-credential") || strings.Contains(string(data), "mock-sensitive-value") {
					t.Fatal("known sensitive values were published")
				}
			} else {
				expected := 3
				if mode == "disabled" {
					expected = 2
				}
				if requests != expected || candidate.State != "proposed" || !candidate.NeedsCuration {
					t.Fatalf("unpublishable evidence not retained: requests=%d state=%s", requests, candidate.State)
				}
			}
			if mode == "retain" || mode == "invalid" || mode == "tool" {
				var count int
				if err := session.qa.db.QueryRow("SELECT count(*) FROM qa_events WHERE kind='ai_auto_retained'").Scan(&count); err != nil || count != 1 {
					t.Fatalf("retain decision was not recorded: %d %v", count, err)
				}
			}
		})
	}
}
