package core

import (
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"
	"time"
)

type containerProbe struct {
	calls int
	last  map[string]any
	fail  bool
}

func (p *containerProbe) NameSpace() string { return "android-mcp" }
func (p *containerProbe) Close()            {}
func (p *containerProbe) Functions() ([]ToolDescriptor, error) {
	return []ToolDescriptor{{
		Name: "search_nodes",
		InputSchema: map[string]any{
			"type": "object", "additionalProperties": false, "required": []string{"snapshot_id"},
			"properties": map[string]any{
				"snapshot_id": map[string]any{"type": "string"},
				"fields": map[string]any{"type": []string{"array", "null"}, "uniqueItems": true,
					"items": map[string]any{"type": "string", "enum": []string{"text", "resourceId", "className", "boundsInScreen"}}},
				"filters":       map[string]any{"type": "object"},
				"text_contains": map[string]any{"type": "string"},
				"limit":         map[string]any{"type": "integer", "minimum": 1},
				"flexible":      map[string]any{"type": []string{"array", "string"}},
			},
		},
	}}, nil
}
func (p *containerProbe) Execute(_, _, arguments string, _ time.Duration) (string, error) {
	p.calls++
	if err := json.Unmarshal([]byte(arguments), &p.last); err != nil {
		return "", err
	}
	if p.fail {
		return "driver details", errors.New("snapshot unavailable")
	}
	return `{"nodes":[{"node_id":1,"text":"observed"}]}`, nil
}

func TestContainerArgumentsDecodeOnlyUnambiguousValidatedContainers(t *testing.T) {
	for _, sample := range []struct {
		name, args    string
		valid, notice bool
	}{
		{"reported-fields-bug", `{"snapshot_id":"s1","fields":"[\"text\", \"resourceId\", \"className\", \"boundsInScreen\"]"}`, true, true},
		{"native-array", `{"snapshot_id":"s1","fields":["text"]}`, true, false},
		{"null", `{"snapshot_id":"s1","fields":null}`, true, false},
		{"object", `{"snapshot_id":"s1","filters":"{\"isEnabled\":true}"}`, true, true},
		{"string-is-allowed", `{"snapshot_id":"s1","flexible":"[\"text\"]"}`, true, false},
		{"invalid-enum", `{"snapshot_id":"s1","fields":"[\"invented\"]"}`, false, false},
		{"duplicate", `{"snapshot_id":"s1","fields":"[\"text\",\"text\"]"}`, false, false},
		{"malformed", `{"snapshot_id":"s1","fields":"[text]"}`, false, false},
		{"not-a-container", `{"snapshot_id":"s1","fields":"null"}`, false, false},
		{"no-number-coercion", `{"snapshot_id":"s1","fields":"[\"text\"]","limit":"10"}`, false, false},
		{"no-unknown-field-removal", `{"snapshot_id":"s1","fields":"[\"text\"]","timeout_seconds":60}`, false, false},
		{"missing-required", `{"fields":"[\"text\"]"}`, false, false},
	} {
		t.Run(sample.name, func(t *testing.T) {
			tm := newToolManager(newWorkspace(t.TempDir()))
			probe := &containerProbe{}
			tm.AddTool(probe.NameSpace(), probe)
			output, err := tm.Call("android-mcp_search_nodes", "call", sample.args, time.Second)
			if (err == nil) != sample.valid {
				t.Fatalf("valid=%v, got %v", sample.valid, err)
			}
			if !sample.valid && probe.calls != 0 {
				t.Fatal("invalid corrected arguments were dispatched")
			}
			if strings.Contains(output, "宿主已按工具 Schema") != sample.notice {
				t.Fatalf("normalization must be explicit: %s", output)
			}
			if sample.name == "reported-fields-bug" && !reflect.DeepEqual(probe.last["fields"], []any{"text", "resourceId", "className", "boundsInScreen"}) {
				t.Fatal("driver did not receive an actual array")
			}
			if sample.name == "string-is-allowed" && probe.last["flexible"] != `["text"]` {
				t.Fatal("legitimate string was changed")
			}
		})
	}
}

func TestContainerCorrectionPreservesDriverFailure(t *testing.T) {
	tm := newToolManager(newWorkspace(t.TempDir()))
	probe := &containerProbe{fail: true}
	tm.AddTool(probe.NameSpace(), probe)
	out, err := tm.Call("android-mcp_search_nodes", "", `{"snapshot_id":"s1","fields":"[\"text\"]"}`, time.Second)
	if err == nil || !strings.Contains(err.Error(), "snapshot unavailable") || !strings.Contains(out, "driver details") || probe.calls != 1 {
		t.Fatalf("driver failure hidden or retried: %q, %v", out, err)
	}
}

func TestSessionContinuesAfterSerializedFieldsWithoutRetry(t *testing.T) {
	rounds := 0
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		rounds++
		w.Header().Set("Content-Type", "text/event-stream")
		delta := map[string]any{"role": "assistant", "content": "CASE-01 observed; continuing CASE-02"}
		finish := "stop"
		if rounds <= 2 {
			args, _ := json.Marshal(map[string]any{"snapshot_id": fmt.Sprintf("s%d", rounds), "fields": `["text"]`})
			delta = map[string]any{"role": "assistant", "tool_calls": []any{map[string]any{
				"index": 0, "id": fmt.Sprintf("call-%d", rounds), "type": "function",
				"function": map[string]any{"name": "android-mcp_search_nodes", "arguments": string(args)},
			}}}
			finish = "tool_calls"
		}
		chunk, _ := json.Marshal(map[string]any{
			"id": "response", "object": "chat.completion.chunk", "model": "test-model",
			"choices": []any{map[string]any{"index": 0, "delta": delta, "finish_reason": finish}},
		})
		fmt.Fprintf(w, "data: %s\n\ndata: [DONE]\n\n", chunk)
	}))
	defer server.Close()
	probe := &containerProbe{}
	session := NewSession(t.TempDir(), Config{
		Skills: t.TempDir(), Module: ModelConfig{BaseUrl: server.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, func(tm *ToolManager, pm *PluginManager) { tm.AddTool(probe.NameSpace(), probe) }, nil)
	defer session.Close()
	if _, err := session.Post("execute CASE-01 then CASE-02", "test-model", nil); err != nil {
		t.Fatal(err)
	}
	if rounds != 3 || probe.calls != 2 || session.toolManager.executionErr != nil {
		t.Fatalf("case progression blocked: rounds=%d, driver=%d", rounds, probe.calls)
	}
}
