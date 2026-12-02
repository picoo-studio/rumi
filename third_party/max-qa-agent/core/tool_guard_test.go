package core

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

type guardedProbe struct {
	calls              int
	fail               bool
	last               string
	listRequiresDevice bool
}

type namedProbe struct{ calls int }

func (p *namedProbe) NameSpace() string { return "android-mcp" }
func (p *namedProbe) Close()            {}
func (p *namedProbe) Functions() ([]ToolDescriptor, error) {
	return []ToolDescriptor{{
		Name: "get_ancestors",
		InputSchema: map[string]any{
			"type": "object", "properties": map[string]any{
				"snapshot_id": map[string]any{"type": "string"},
				"node_id":     map[string]any{"type": "string"},
			}, "required": []string{"snapshot_id", "node_id"}, "additionalProperties": false,
		},
	}}, nil
}
func (p *namedProbe) Execute(_, _, _ string, _ time.Duration) (string, error) {
	p.calls++
	return "actual registered tool", nil
}

func TestInvalidToolSuffixGivesExactHintAndLimitsDistinctVariants(t *testing.T) {
	tm := newToolManager(newWorkspace(t.TempDir()))
	probe := &namedProbe{}
	tm.AddTool(probe.NameSpace(), probe)
	for i, suffix := range []string{"placeholder", "2", "3"} {
		_, err := tm.Call("android-mcp_get_ancestors_"+suffix, "invalid", "{}", time.Second)
		if err == nil || !strings.Contains(err.Error(), "调用未发送") ||
			!strings.Contains(err.Error(), "android-mcp_get_ancestors") || probe.calls != 0 {
			t.Fatalf("invalid variant %d: calls=%d err=%v", i, probe.calls, err)
		}
		if i < 2 && tm.executionErr != nil {
			t.Fatalf("stopped before the model could correct its mistake: %v", err)
		}
	}
	if tm.executionErr == nil || !strings.Contains(tm.executionErr.Error(), "防循环保护") {
		t.Fatal("distinct invented suffixes did not trigger a shared circuit breaker")
	}
	if _, err := tm.Call("android-mcp_get_ancestors", "valid", `{"snapshot_id":"s","node_id":"n"}`, time.Second); err == nil || probe.calls != 0 {
		t.Fatal("tool call was executed after stopping the turn")
	}
	tm.beginTurn()
	if _, err := tm.Call("android-mcp_get_ancestors", "valid", `{"snapshot_id":"s","node_id":"n"}`, time.Second); err != nil || probe.calls != 1 {
		t.Fatalf("new turn could not use the exact registered name: %v", err)
	}
}

func TestSessionStopsInventedSuffixLoopWithinThreeModelCalls(t *testing.T) {
	requests := 0
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests++
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprintf(w, "data: {\"id\":\"probe\",\"object\":\"chat.completion.chunk\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call-%d\",\"type\":\"function\",\"function\":{\"name\":\"android-mcp_get_ancestors_%d\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n", requests, requests)
	}))
	defer server.Close()
	probe := &namedProbe{}
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Module: ModelConfig{BaseUrl: server.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, func(tm *ToolManager, _ *PluginManager) { tm.AddTool(probe.NameSpace(), probe) }, nil)
	defer session.Close()
	_, err := session.Post("synthetic loop test", "test-model", nil)
	if err == nil || !strings.Contains(err.Error(), "防循环保护") || requests != 3 || probe.calls != 0 {
		t.Fatalf("suffix loop: err=%v model requests=%d actual calls=%d", err, requests, probe.calls)
	}
	state, err := session.QA().Snapshot("")
	if err != nil || state.Metrics.RejectedToolCalls != 3 || state.Metrics.ToolCalls != 0 {
		t.Fatalf("rejected calls were not recorded correctly: %+v %v", state.Metrics, err)
	}
	history := session.HistoryMessage()
	last := history[len(history)-1]
	if last.Role != "assistant" || !strings.Contains(last.Message.OfAssistant.Content.OfString.Value, "执行已停止") {
		t.Fatal("explicit stop reason missing from conversation")
	}
}

func (p *guardedProbe) NameSpace() string { return "android-mcp" }
func (p *guardedProbe) Close()            {}
func (p *guardedProbe) Functions() ([]ToolDescriptor, error) {
	if p.listRequiresDevice {
		return []ToolDescriptor{{
			Name: "list_devices",
			InputSchema: map[string]any{
				"type": "object", "properties": map[string]any{"device_id": map[string]any{"type": "string"}},
				"required": []string{"device_id"}, "additionalProperties": false,
			},
		}}, nil
	}
	return []ToolDescriptor{{
		Name: "list_devices",
		InputSchema: map[string]any{
			"type": "object", "properties": map[string]any{}, "additionalProperties": false,
		},
	}}, nil
}
func (p *guardedProbe) Execute(_, _, arguments string, _ time.Duration) (string, error) {
	p.calls++
	p.last = arguments
	if p.fail {
		return "", errors.New("device unavailable")
	}
	return "device ready", nil
}

func TestToolArgumentGuardRejectsBeforeExecutionAndAllowsCorrection(t *testing.T) {
	tm := newToolManager(newWorkspace(t.TempDir()))
	probe := &guardedProbe{}
	tm.AddTool(probe.NameSpace(), probe)
	for _, args := range []string{`[]`, `{"broken"`} {
		_, err := tm.Call("android-mcp_list_devices", "bad", args, time.Second)
		if err == nil || !strings.Contains(err.Error(), "调用未发送") || probe.calls != 0 {
			t.Fatalf("invalid arguments reached driver: calls=%d err=%v", probe.calls, err)
		}
	}
	if _, err := tm.Call("android-mcp_list_devices", "fixed", `{}`, time.Second); err != nil {
		t.Fatal(err)
	}
	if probe.calls != 1 || tm.executionErr != nil || len(tm.failures) != 0 {
		t.Fatal("corrected successful call did not clear the failure count")
	}
	if _, err := tm.Call("bad-format", "", `{}`, time.Second); err == nil {
		t.Fatal("malformed action did not return an error")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := tm.CallContext(ctx, "android-mcp_list_devices", "", `{}`, time.Second); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancellation lost: %v", err)
	}
}

func TestDeviceListCorrectionIsExplicitAndPreservesFailures(t *testing.T) {
	for _, args := range []string{
		`{"device_id":"synthetic"}`,
		`{"package_name":"synthetic"}`,
		`{"path":"synthetic"}`,
		`{"case_id":"synthetic"}`,
		`{"plan_id":"synthetic"}`,
		`{"evidence":"synthetic"}`,
	} {
		t.Run(args, func(t *testing.T) {
			_, ledger := testQAStore(t)
			tm := newToolManager(newWorkspace(t.TempDir()))
			tm.audit = ledger
			probe := &guardedProbe{}
			tm.AddTool(probe.NameSpace(), probe)
			out, err := tm.Call("android-mcp_list_devices", "list", args, time.Second)
			if err != nil || probe.calls != 1 || probe.last != "{}" ||
				!strings.Contains(out, "未筛选的设备列表") || !strings.Contains(out, "核对实际 device_id") {
				t.Fatalf("unsafe or missing correction: calls=%d args=%q err=%v", probe.calls, probe.last, err)
			}
			state, err := ledger.Snapshot("")
			if err != nil || len(state.Receipts) != 1 || state.Receipts[0].Status != "success" ||
				state.Receipts[0].SHA256 != fmt.Sprintf("%x", sha256.Sum256([]byte(out))) {
				t.Fatalf("corrected output was not correctly audited: %v", err)
			}
			probe.fail = true
			out, err = tm.Call("android-mcp_list_devices", "failed", args, time.Second)
			if err == nil || !strings.Contains(err.Error(), "device unavailable") ||
				!strings.Contains(out, "未筛选的设备列表") || probe.calls != 2 {
				t.Fatalf("driver error hidden or retried: calls=%d err=%v", probe.calls, err)
			}
		})
	}
	t.Run("changed-schema", func(t *testing.T) {
		tm := newToolManager(newWorkspace(t.TempDir()))
		probe := &guardedProbe{listRequiresDevice: true}
		tm.AddTool(probe.NameSpace(), probe)
		if _, err := tm.Call("android-mcp_list_devices", "list", `{"path":"synthetic"}`, time.Second); err == nil || probe.calls != 0 {
			t.Fatalf("changed device-list contract bypassed: calls=%d err=%v", probe.calls, err)
		}
	})
}

func TestKnowledgeListCorrectsUnsupportedArgumentsWithoutSelectingProject(t *testing.T) {
	_, knowledge := testKnowledge(t)
	tm := newToolManager(newWorkspace(t.TempDir()))
	tm.AddTool("knowledge", knowledge)
	for _, args := range []string{
		`{"arguments":"[{\"name\":\"knowledge_list\",\"input\":{},\"timeoutSeconds\":60}]"}`,
		`{"project":"restaurant"}`,
	} {
		out, err := tm.Call("knowledge_list", "list", args, time.Second)
		if err != nil || !strings.Contains(out, "未筛选的项目目录") ||
			!strings.Contains(out, "restaurant") || !strings.Contains(out, "retail") {
			t.Fatalf("knowledge directory correction: %s %v", out, err)
		}
	}
	if _, err := tm.Call("knowledge_search", "search", `{"project":"restaurant"}`, time.Second); err == nil {
		t.Fatal("knowledge search accepted missing query")
	}
}

func TestSessionContinuesAfterKnowledgeListArgumentCorrection(t *testing.T) {
	dir, _ := testKnowledge(t)
	requests := 0
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests++
		w.Header().Set("Content-Type", "text/event-stream")
		if requests == 1 {
			args, _ := json.Marshal(`{"arguments":"[{\"name\":\"knowledge_list\",\"input\":{},\"timeoutSeconds\":60}]"}`)
			fmt.Fprintf(w, "data: {\"id\":\"first\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call-list\",\"type\":\"function\",\"function\":{\"name\":\"knowledge_list\",\"arguments\":%s}}]},\"finish_reason\":\"tool_calls\"}]}\n\n", args)
		} else {
			var body struct {
				Messages []struct {
					Role    string `json:"role"`
					Content string `json:"content"`
				} `json:"messages"`
			}
			if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
				t.Error(err)
			} else if last := body.Messages[len(body.Messages)-1]; last.Role != "tool" || !strings.Contains(last.Content, "未筛选的项目目录") {
				t.Errorf("missing corrected result: %+v", last)
			}
			fmt.Fprint(w, "data: {\"id\":\"second\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"目录已读取\"},\"finish_reason\":\"stop\"}]}\n\n")
		}
		fmt.Fprint(w, "data: [DONE]\n\n")
	}))
	defer server.Close()
	session := NewSession(t.TempDir(), Config{
		Knowledge: dir, Skills: t.TempDir(), Module: ModelConfig{BaseUrl: server.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, nil, nil)
	defer session.Close()
	response, err := session.Post("list projects", "test-model", nil)
	if err != nil || requests != 2 || response.Choices[0].Message.Content != "目录已读取" {
		t.Fatalf("knowledge-list correction did not allow continuation: requests=%d err=%v", requests, err)
	}
}

func TestSessionContinuesAfterDeviceListArgumentCorrection(t *testing.T) {
	requests := 0
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests++
		delta := map[string]any{"role": "assistant", "content": "Device list checked."}
		finish := "stop"
		if requests == 1 {
			delta = map[string]any{"role": "assistant", "tool_calls": []any{map[string]any{
				"index": 0, "id": "list-call", "type": "function",
				"function": map[string]any{"name": "android-mcp_list_devices", "arguments": `{"path":"synthetic"}`},
			}}}
			finish = "tool_calls"
		}
		chunk, _ := json.Marshal(map[string]any{
			"id": "response", "object": "chat.completion.chunk", "model": "test-model",
			"choices": []any{map[string]any{"index": 0, "delta": delta, "finish_reason": finish}},
		})
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprintf(w, "data: %s\n\ndata: [DONE]\n\n", chunk)
	}))
	defer model.Close()
	probe := &guardedProbe{}
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Module: ModelConfig{BaseUrl: model.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, func(tm *ToolManager, _ *PluginManager) { tm.AddTool(probe.NameSpace(), probe) }, nil)
	defer session.Close()
	if _, err := session.Post("check devices", "test-model", nil); err != nil {
		t.Fatal(err)
	}
	if requests != 2 || probe.calls != 1 || probe.last != "{}" || session.toolManager.executionErr != nil {
		t.Fatalf("device list was repeated or interrupted: requests=%d calls=%d", requests, probe.calls)
	}
	found := false
	for _, entry := range session.HistoryMessage() {
		if entry.Message.OfTool != nil && strings.Contains(entry.Message.OfTool.Content.OfString.Value, "未筛选的设备列表") {
			found = true
		}
	}
	if !found {
		t.Fatal("correction notice was not retained in history")
	}
}

func TestSessionStopsRepeatedFailureWithoutAnotherModelRound(t *testing.T) {
	for _, invalidArguments := range []bool{true, false} {
		t.Run(fmt.Sprint("invalidArguments=", invalidArguments), func(t *testing.T) {
			requests := 0
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests++
				args := `{}`
				if invalidArguments {
					args = `[]`
				}
				w.Header().Set("Content-Type", "text/event-stream")
				fmt.Fprintf(w, "data: {\"id\":\"probe\",\"object\":\"chat.completion.chunk\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call-%d\",\"type\":\"function\",\"function\":{\"name\":\"android-mcp_list_devices\",\"arguments\":\"%s\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n", requests, args)
			}))
			defer server.Close()
			probe := &guardedProbe{fail: !invalidArguments}
			session := NewSession(t.TempDir(), Config{
				Skills: t.TempDir(),
				Module: ModelConfig{BaseUrl: server.URL, Models: []string{"test-model"}, IsChatModel: true},
			}, func(tm *ToolManager, pm *PluginManager) {
				tm.AddTool(probe.NameSpace(), probe)
			}, nil)
			defer session.Close()
			_, err := session.Post("execute case", "test-model", nil)
			if err == nil || !strings.Contains(err.Error(), "防循环保护") {
				t.Fatalf("missing explicit circuit stop: %v", err)
			}
			wantCalls := 3
			if invalidArguments {
				wantCalls = 0
			}
			if requests != 6 || probe.calls != wantCalls {
				t.Fatalf("unbounded loop: model=%d driver=%d", requests, probe.calls)
			}
			history := session.HistoryMessage()
			last := history[len(history)-1]
			if last.Role != "assistant" || !strings.Contains(last.Message.OfAssistant.Content.OfString.Value, "执行已停止") {
				t.Fatal("stop reason not persisted in conversation")
			}
			before := probe.calls
			if _, err := session.toolManager.Call("android-mcp_list_devices", "", `{}`, time.Second); err == nil || probe.calls != before {
				t.Fatal("further tools ran after circuit opened")
			}
			session.toolManager.beginTurn()
			probe.fail = false
			if _, err := session.toolManager.Call("android-mcp_list_devices", "", `{}`, time.Second); err != nil {
				t.Fatalf("new user turn cannot recover: %v", err)
			}
		})
	}
}
