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

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

func TestLocalMCPStaleSnapshotCannotBeReplayedAndErrorCodeSurvives(t *testing.T) {
	server := mcp.NewServer(&mcp.Implementation{Name: "snapshot-test", Version: "1"}, nil)
	var actions atomic.Int32
	server.AddTool(&mcp.Tool{Name: "act_node", InputSchema: map[string]any{"type": "object"}},
		func(context.Context, *mcp.CallToolRequest) (*mcp.CallToolResult, error) {
			actions.Add(1)
			return &mcp.CallToolResult{IsError: true, StructuredContent: map[string]any{
				"error": map[string]any{"code": "STALE_SNAPSHOT", "message": "fresh observation required"},
			}}, nil
		})
	server.AddTool(&mcp.Tool{Name: "observe_ui", InputSchema: map[string]any{"type": "object"}},
		func(context.Context, *mcp.CallToolRequest) (*mcp.CallToolResult, error) {
			return &mcp.CallToolResult{StructuredContent: map[string]any{"snapshot_id": "new"}}, nil
		})
	httpServer := httptest.NewServer(mcp.NewStreamableHTTPHandler(func(*http.Request) *mcp.Server { return server }, nil))
	defer httpServer.Close()
	client := mcp.NewClient(&mcp.Implementation{Name: "test", Version: "1"}, nil)
	connection, err := client.Connect(context.Background(), &mcp.StreamableClientTransport{Endpoint: httpServer.URL}, nil)
	if err != nil {
		t.Fatal(err)
	}
	tool := &LocalMCPTool{name: "android-mcp", server: connection}
	defer tool.Close()
	for i := 0; i < 2; i++ {
		_, err := tool.Execute("act_node", "", `{"snapshot_id":"old","node_id":71}`, time.Second)
		var failed *MCPToolError
		if !errors.As(err, &failed) || failed.Code != "STALE_SNAPSHOT" || !strings.Contains(err.Error(), "STALE_SNAPSHOT") {
			t.Fatalf("structured error lost: %v", err)
		}
	}
	if actions.Load() != 1 {
		t.Fatalf("stale click was replayed %d times", actions.Load())
	}
	if _, err := tool.Execute("observe_ui", "", `{}`, time.Second); err != nil {
		t.Fatal(err)
	}
	_, _ = tool.Execute("act_node", "", `{"snapshot_id":"old","node_id":38}`, time.Second)
	if actions.Load() != 1 {
		t.Fatal("fresh observation incorrectly made old snapshot usable")
	}
	_, _ = tool.Execute("act_node", "", `{"snapshot_id":"new","node_id":9}`, time.Second)
	if actions.Load() != 2 {
		t.Fatal("fresh snapshot was blocked by old snapshot failure")
	}
	if toolErr := mcpResultError(`{"error":{"code":"ACTION_NOT_SUPPORTED","message":"native target action is unavailable"}}`); !strings.Contains(toolErr.Error(), "ACTION_NOT_SUPPORTED") {
		t.Fatal("action error code lost")
	}
}

func TestToolIsolationLeavesIndependentToolsAndReportingAvailable(t *testing.T) {
	tm := newToolManager(newWorkspace(t.TempDir()))
	failed, independent := &guardedProbe{fail: true}, &guardedProbe{}
	tm.AddTool("broken", failed)
	tm.AddTool("independent", independent)
	for i := 0; i < 3; i++ {
		if _, err := tm.Call("broken_list_devices", "", `{}`, time.Second); err == nil {
			t.Fatal("failure concealed")
		}

	}
	if tm.executionErr != nil || tm.blockedActions["broken_list_devices"] == nil {
		t.Fatal("single tool failure stopped the entire turn")
	}
	if _, err := tm.Call("independent_list_devices", "", `{}`, time.Second); err != nil {
		t.Fatalf("independent case blocked: %v", err)
	}
	if _, err := tm.Call("broken_list_devices", "", `{}`, time.Second); err == nil {
		t.Fatal("isolated action dispatched")
	}
	if failed.calls != 3 || independent.calls != 1 || tm.executionErr != nil {
		t.Fatal("isolation or continuation semantics incorrect")
	}
}

func TestNewUserRequestCanRetryPreviouslyIsolatedTool(t *testing.T) {
	requests := 0
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests++
		delta := map[string]any{"role": "assistant", "content": "reported current result"}
		finish := "stop"
		if requests <= 3 || requests == 5 {
			delta = map[string]any{"role": "assistant", "tool_calls": []any{map[string]any{
				"index": 0, "id": fmt.Sprintf("call-%d", requests), "type": "function",
				"function": map[string]any{"name": "broken_list_devices", "arguments": "{}"},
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

	probe := &guardedProbe{fail: true}
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Module: ModelConfig{BaseUrl: model.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, func(tm *ToolManager, _ *PluginManager) {
		tm.AddTool("broken", probe)
	}, nil)
	defer session.Close()

	if _, err := session.Post("check device", "test-model", nil); err != nil {
		t.Fatal(err)
	}
	if probe.calls != 3 || session.toolManager.blockedActions["broken_list_devices"] == nil {
		t.Fatal("first request did not isolate the failing tool")
	}
	probe.fail = false
	if _, err := session.Post("device is fixed, continue", "test-model", nil); err != nil {
		t.Fatalf("new request could not retry the tool: %v", err)
	}
	if requests != 6 || probe.calls != 4 || session.toolManager.blockedActions["broken_list_devices"] != nil {
		t.Fatalf("new request did not dispatch the recovered tool: model=%d calls=%d", requests, probe.calls)
	}
}

func TestSessionContinuesIndependentCaseAfterToolIsolation(t *testing.T) {
	requests := 0
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests++
		delta := map[string]any{"role": "assistant", "content": "CASE-01 blocked; CASE-02 checked; results retained"}
		finish := "stop"
		if requests <= 4 {
			name := "broken_list_devices"
			if requests == 4 {
				name = "independent_list_devices"
			}
			delta = map[string]any{"role": "assistant", "tool_calls": []any{map[string]any{
				"index": 0, "id": fmt.Sprintf("call-%d", requests), "type": "function",
				"function": map[string]any{"name": name, "arguments": "{}"},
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
	broken, independent := &guardedProbe{fail: true}, &guardedProbe{}
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Module: ModelConfig{BaseUrl: model.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, func(tm *ToolManager, pm *PluginManager) {
		tm.AddTool("broken", broken)
		tm.AddTool("independent", independent)
	}, nil)
	defer session.Close()
	if _, err := session.Post("execute both cases; report blockers, continue independent cases", "test-model", nil); err != nil {
		t.Fatalf("batch stopped instead of isolating tool: %v", err)
	}
	if requests != 5 || broken.calls != 3 || independent.calls != 1 {
		t.Fatalf("unexpected progression: rounds=%d broken=%d independent=%d", requests, broken.calls, independent.calls)
	}
	history := session.HistoryMessage()
	last := history[len(history)-1]
	if last.Role != "assistant" || !strings.Contains(last.Message.OfAssistant.Content.OfString.Value, "CASE-01 blocked") {
		t.Fatal("final per-case outcome was not retained")
	}
}
