package logviewer

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"
	"testing"
)

func TestCompleteDetailsAndToolResults(t *testing.T) {
	for _, inline := range []bool{false, true} {
		t.Run(fmt.Sprintf("inline=%v", inline), func(t *testing.T) {
			f := newFixture(t, inline)
			request := `{"model":"test-model","messages":[` + developerMessage + `,` + userMessage + `],"tools":[{"type":"function","function":{"name":"work.run","description":"完整工具说明","strict":false,"parameters":{"type":"object","properties":{"mode":{"type":"string","enum":["fast","full"],"default":"full"}},"required":["mode"],"additionalProperties":false}}}],"temperature":0,"parallel_tool_calls":false,"tool_choice":"auto","response_format":{"type":"json_object"},"vendor_request":{"nullable":null,"enabled":false}}`
			response := `{"id":"completion-test","model":"test-model","object":"chat.completion","created":1792740000,"system_fingerprint":"fp-test","service_tier":"default","metadata":{"trace_id":"trace-test"},"moderation":{"flagged":false},"vendor_response":{"zero":0,"nil":null},"usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120,"prompt_tokens_details":{"cached_tokens":70,"cache_write_tokens":10},"completion_tokens_details":{"reasoning_tokens":12},"vendor_tokens":4},"choices":[{"index":3,"finish_reason":"tool_calls","logprobs":{"content":[{"token":"ok","logprob":-0.1}]},"vendor_choice":false,"message":{"role":"assistant","content":"","reasoning_content":"有记录的推理字段","refusal":null,"annotations":[{"type":"citation","source":"local"}],"audio":{"id":"audio-test"},"vendor_message":{"a":0},"tool_calls":[{"id":"work-1","type":"function","function":{"name":"work.run","arguments":"{\"mode\":\"full\"}"}}]}},{"index":7,"finish_reason":"stop","message":{"role":"assistant","content":"备选","refusal":"recorded refusal","tool_calls":[{"id":"alternative","type":"custom","custom":{"name":"custom.run","input":"opaque text"}}]}}]}`
			f.add(t, 1, request, response)
			f.add(t, 10, requestJSON(developerMessage, userMessage, workMessage, workResult), responseJSON(`{"role":"assistant","content":"done"}`, false))
			store := fixtureStore(t, f.root)
			detail, err := store.Round(context.Background(), "session_fixture", 1)
			if err != nil {
				t.Fatal(err)
			}
			if detail.Request != request || detail.Response != response || detail.Round.RequestBytes != len(request) ||
				detail.Round.ResponseBytes != len(response) || detail.Round.ChoiceCount != 2 {
				t.Fatalf("raw payloads and exact byte/choice counts must be preserved: %+v", detail.Round)
			}
			if len(detail.Choices) != 2 || *detail.Choices[0].Index != 3 || *detail.Choices[1].Index != 7 ||
				detail.Choices[1].FinishReason != "stop" || len(detail.Responses) != 2 {
				t.Fatalf("all choice indices and finish reasons must survive: %+v", detail.Choices)
			}
			var message map[string]json.RawMessage
			if err := json.Unmarshal(detail.Choices[0].Message.Raw, &message); err != nil {
				t.Fatal(err)
			}
			for _, key := range []string{"reasoning_content", "refusal", "annotations", "audio", "vendor_message", "tool_calls"} {
				if _, ok := message[key]; !ok {
					t.Errorf("missing message field %q", key)
				}
			}
			if !strings.Contains(string(detail.Choices[0].Raw), `"logprob":-0.1`) ||
				!strings.Contains(string(detail.Choices[0].Raw), `"vendor_choice":false`) {
				t.Fatal("choice-specific probability and extension fields must not be discarded")
			}
			if len(detail.Executions) != 2 || detail.Executions[0].Status != "returned" ||
				detail.Executions[0].ResultRoundID == nil || *detail.Executions[0].ResultRoundID != 10 ||
				len(detail.Executions[0].Results) != 1 || detail.Executions[0].Results[0].Content != "done" ||
				detail.Executions[1].Status != "alternative" || detail.Executions[1].Call.Arguments != "opaque text" {
				t.Fatalf("incorrect call/result association or alternative-choice inference: %+v", detail.Executions)
			}
			if detail.PreviousID != nil || detail.NextID == nil || *detail.NextID != 10 ||
				detail.Source.Database == "" || (detail.Source.Storage == "sqlite-json") != inline {
				t.Fatalf("incorrect source/neighbor metadata: %+v", detail)
			}
			if _, err := json.Marshal(detail); err != nil {
				t.Fatalf("complete details must remain JSON-serializable: %v", err)
			}
			overview, err := store.Overview(context.Background(), "session_fixture")
			if err != nil || overview.Stats.ToolCalls != 2 {
				t.Fatalf("overview must count all response calls: %+v, %v", overview, err)
			}
		})
	}
}

func TestBrokenChoiceDoesNotDiscardOtherChoicesOrUsage(t *testing.T) {
	f := newFixture(t, true)
	response := `{"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12},"choices":[{"index":0,"finish_reason":"stop","message":{"content":"missing role"}},{"index":1,"finish_reason":"length","logprobs":null,"message":{"role":"assistant","content":"still available","vendor_field":false}}]}`
	f.add(t, 1, requestJSON(developerMessage), response)
	store := fixtureStore(t, f.root)
	detail, err := store.Round(context.Background(), "session_fixture", 1)
	if err != nil {
		t.Fatal(err)
	}
	if len(detail.Choices) != 2 || detail.Choices[0].Error == "" || detail.Choices[0].Message != nil ||
		detail.Choices[1].Message == nil || detail.Choices[1].Message.Content != "still available" ||
		detail.Round.Usage == nil || detail.Round.Usage.TotalTokens != 12 || detail.Round.Error == "" {
		t.Fatalf("a malformed choice must not hide valid siblings or usage: %+v", detail)
	}
}

func TestToolResultEvidence(t *testing.T) {
	for _, tt := range []struct {
		name       string
		current    []string
		next       []string
		response   string
		wantStatus string
		results    int
	}{
		{"error", []string{developerMessage}, []string{developerMessage, workMessage, `{"role":"tool","tool_call_id":"work-1","content":"error: failed"}`}, responseJSON(workMessage, false), "error", 1},
		{"wrong ID", []string{developerMessage}, []string{developerMessage, `{"role":"tool","tool_call_id":"other","content":"done"}`}, responseJSON(workMessage, false), "unobserved", 0},
		{"old result not new", []string{developerMessage, workMessage, workResult}, []string{developerMessage, workMessage, workResult}, responseJSON(workMessage, false), "unobserved", 0},
		{"multiple returns", []string{developerMessage}, []string{developerMessage, workResult, workResult}, responseJSON(workMessage, false), "ambiguous", 2},
		{"pending", []string{developerMessage}, nil, responseJSON(workMessage, false), "pending", 0},
		{"duplicate call ID", []string{developerMessage}, []string{developerMessage, workResult}, responseJSON(`{"role":"assistant","tool_calls":[{"id":"work-1","type":"function","function":{"name":"one","arguments":"{}"}},{"id":"work-1","type":"function","function":{"name":"two","arguments":"{}"}}]}`, false), "ambiguous", 0},
	} {
		t.Run(tt.name, func(t *testing.T) {
			f := newFixture(t, true)
			f.add(t, 1, requestJSON(tt.current...), tt.response)
			if tt.next != nil {
				f.add(t, 2, requestJSON(tt.next...), responseJSON(`{"role":"assistant","content":"next"}`, false))
			}
			detail, err := fixtureStore(t, f.root).Round(context.Background(), "session_fixture", 1)
			if err != nil {
				t.Fatal(err)
			}
			if len(detail.Executions) == 0 || detail.Executions[0].Status != tt.wantStatus ||
				len(detail.Executions[0].Results) != tt.results {
				t.Fatalf("incorrect evidence: %+v", detail.Executions)
			}
		})
	}
}
