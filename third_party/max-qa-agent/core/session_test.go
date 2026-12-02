package core

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

type sessionProbeTool struct {
	calls atomic.Int32
}

func TestChatSessionRecoversTruncatedStreamWithoutExecutingPartialToolCall(t *testing.T) {
	for _, sample := range []struct {
		name  string
		error string
	}{
		{"gateway error", `data: {"error":{"message":"litellm.APIConnectionError: Response payload is not completed: TransferEncodingError","code":"500"}}` + "\n\n"},
		{"premature eof", ""},
	} {
		t.Run(sample.name, func(t *testing.T) {
			var requests atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "text/event-stream")
				switch requests.Add(1) {
				case 1:
					fmt.Fprint(w, "data: {\"id\":\"second\",\"object\":\"chat.completion.chunk\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call-complete\",\"type\":\"function\",\"function\":{\"name\":\"probe_check\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n")
				case 2:
					fmt.Fprint(w, "data: {\"id\":\"first\",\"object\":\"chat.completion.chunk\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call-abandoned\",\"type\":\"function\",\"function\":{\"name\":\"probe_check\",\"arguments\":\"{}\"}}]}}]}\n\n")
					fmt.Fprint(w, sample.error)
				default:
					var body struct {
						Messages []struct {
							Role    string `json:"role"`
							Content string `json:"content"`
						} `json:"messages"`
					}
					if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
						t.Error(err)
					} else if last := body.Messages[len(body.Messages)-1]; last.Role != "tool" || last.Content != "observed-ready" {
						t.Errorf("retry lost the earlier tool result: %+v", last)
					}
					fmt.Fprint(w, "data: {\"id\":\"third\",\"object\":\"chat.completion.chunk\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"verified\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
				}
			}))
			defer server.Close()
			probe := &sessionProbeTool{}
			session := NewSession(t.TempDir(), Config{
				Skills: t.TempDir(), Module: ModelConfig{BaseUrl: server.URL, Models: []string{"test-model"}, IsChatModel: true},
			}, func(tm *ToolManager, _ *PluginManager) { tm.AddTool(probe.NameSpace(), probe) }, nil)
			defer session.Close()
			retries := 0
			response, err := session.Post("check", "test-model", func(chunk ModelChunk) {
				if chunk.ID == "host-model-attempt-retry" {
					retries++
				}
			})
			if err != nil || requests.Load() != 3 || probe.calls.Load() != 1 || retries != 1 {
				t.Fatalf("recovery: requests=%d tool calls=%d retries=%d err=%v", requests.Load(), probe.calls.Load(), retries, err)
			}
			if response.Choices[0].Message.Content != "verified" {
				t.Fatalf("unexpected result: %+v", response.Choices)
			}
			history, err := json.Marshal(session.HistoryMessage())
			if err != nil || strings.Contains(string(history), "call-abandoned") || !strings.Contains(string(history), "call-complete") {
				t.Fatalf("incomplete tool call entered durable history: %v", err)
			}
		})
	}
}

func TestChatSessionDoesNotRetryUnrelatedStreamErrorOrCancellation(t *testing.T) {
	for _, cancel := range []bool{false, true} {
		t.Run(fmt.Sprintf("cancel=%t", cancel), func(t *testing.T) {
			var requests atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests.Add(1)
				w.Header().Set("Content-Type", "text/event-stream")
				if cancel {
					fmt.Fprint(w, "data: {\"id\":\"partial\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n")
				} else {
					fmt.Fprint(w, "data: {\"error\":{\"message\":\"invalid credentials\",\"code\":\"401\"}}\n\n")
				}
			}))
			defer server.Close()
			session := NewSession(t.TempDir(), Config{
				Skills: t.TempDir(), Module: ModelConfig{BaseUrl: server.URL, Models: []string{"test-model"}, IsChatModel: true},
			}, nil, nil)
			defer session.Close()
			ctx, stop := context.WithCancel(context.Background())
			defer stop()
			_, err := session.PostContext(ctx, "check", "test-model", func(chunk ModelChunk) {
				if cancel && chunk.ID == "host-model-attempt-retry" {
					stop()
				}
			})
			if err == nil || requests.Load() != 1 || (cancel && !errors.Is(err, context.Canceled)) {
				t.Fatalf("unexpected retry or missing error: requests=%d err=%v", requests.Load(), err)
			}
		})
	}
}

func TestChatSessionStopsAfterOneIncompleteStreamRetry(t *testing.T) {
	var requests atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests.Add(1)
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, "data: {\"id\":\"partial\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n")
	}))
	defer server.Close()
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Module: ModelConfig{BaseUrl: server.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, nil, nil)
	defer session.Close()
	_, err := session.Post("check", "test-model", nil)
	if !errors.Is(err, errIncompleteModelStream) || requests.Load() != 2 {
		t.Fatalf("incomplete stream did not stop after one retry: requests=%d err=%v", requests.Load(), err)
	}
}

func (p *sessionProbeTool) NameSpace() string { return "probe" }
func (p *sessionProbeTool) Close()            {}
func (p *sessionProbeTool) Functions() ([]ToolDescriptor, error) {
	return []ToolDescriptor{{
		Name: "check",
		InputSchema: map[string]any{
			"type": "object", "properties": map[string]any{},
		},
	}}, nil
}
func (p *sessionProbeTool) Execute(action, callID, arguments string, timeout time.Duration) (string, error) {
	p.calls.Add(1)
	return "observed-ready", nil
}

func TestChatSessionKeepsAPIForToolRounds(t *testing.T) {
	var requests atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/chat/completions" {
			t.Errorf("unexpected model endpoint: %s", r.URL.Path)
			http.Error(w, "wrong model API", http.StatusNotFound)
			return
		}
		var body struct {
			Messages []struct {
				Role    string `json:"role"`
				Content string `json:"content"`
			} `json:"messages"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Errorf("decode request: %v", err)
			http.Error(w, "invalid request", http.StatusBadRequest)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		if requests.Add(1) == 1 {
			fmt.Fprint(w, "data: {\"id\":\"first\",\"object\":\"chat.completion.chunk\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call-probe\",\"type\":\"function\",\"function\":{\"name\":\"probe_check\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n")
		} else {
			last := body.Messages[len(body.Messages)-1]
			if last.Role != "tool" || last.Content != "observed-ready" {
				t.Errorf("missing actual tool result: %+v", last)
			}
			fmt.Fprint(w, "data: {\"id\":\"second\",\"object\":\"chat.completion.chunk\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"verified\"},\"finish_reason\":\"stop\"}]}\n\n")
		}
		fmt.Fprint(w, "data: [DONE]\n\n")
	}))
	defer server.Close()
	probe := &sessionProbeTool{}
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(),
		Module: ModelConfig{BaseUrl: server.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, func(tm *ToolManager, pm *PluginManager) {
		tm.AddTool(probe.NameSpace(), probe)
	}, nil)
	defer session.Close()
	response, err := session.Post("Check the tool", "test-model", nil)
	if err != nil {
		t.Fatal(err)
	}
	if requests.Load() != 2 || probe.calls.Load() != 1 {
		t.Fatalf("requests=%d, tool calls=%d", requests.Load(), probe.calls.Load())
	}
	if len(response.Choices) != 1 || response.Choices[0].Message.Content != "verified" {
		t.Fatalf("unexpected response: %+v", response.Choices)
	}
}
