package core

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/openai/openai-go/v3"
)

func compactionHistory(t *testing.T, turns int) []MessageEntry {
	t.Helper()
	entries := []MessageEntry{{ID: 1, Message: Message(openai.DeveloperMessage("safety rules"))}}
	for i := 0; i < turns; i++ {
		entries = append(entries, MessageEntry{ID: int64(10000 + i), Message: Message(openai.UserMessage(fmt.Sprintf("test turn %d", i)))})
		entries = append(entries, historyPair(t, i, strings.Repeat("测", 8000))...)
	}
	entries = append(entries, MessageEntry{ID: 99999, Message: Message(openai.UserMessage("current task, verify device before side effects"))})
	entries = append(entries, historyPair(t, 90000, "current live QA status")...)
	return entries
}

func TestModelCompactionPreservesHistoryAndCurrentToolPairs(t *testing.T) {
	entries := compactionHistory(t, 12)
	before, err := json.Marshal(entries)
	if err != nil {
		t.Fatal(err)
	}
	var selected []MessageEntry
	measure := func(value []MessageEntry) (int, error) {
		selected = value
		raw, err := json.Marshal(value)
		return len(raw), err
	}
	changed, err := compactModelContext(entries, 100000, measure)
	if err != nil || !changed {
		t.Fatalf("compaction: changed=%v err=%v", changed, err)
	}
	raw, err := json.Marshal(selected)
	if err != nil || len(raw) > 100000-256 {
		t.Fatalf("budget exceeded: %d %v", len(raw), err)
	}
	after, _ := json.Marshal(entries)
	if string(before) != string(after) {
		t.Fatal("original persisted entries were modified")
	}
	if selected[0].Message.OfDeveloper == nil || !strings.Contains(string(raw), "不得自动重放未知操作") {
		t.Fatal("safety instructions or explicit omission warning missing")
	}
	if selected[len(selected)-3].ID != 99999 || selected[len(selected)-2].ID != entries[len(entries)-2].ID ||
		selected[len(selected)-1].Message.OfTool.Content.OfString.Value != "current live QA status" {
		t.Fatal("current user request or current tool evidence changed")
	}
	if !strings.Contains(string(raw), "完整内容仍在会话历史中") {
		t.Fatal("old truncated outputs were not identified")
	}
	pending := map[string]bool{}
	for _, entry := range selected {
		if a := entry.Message.OfAssistant; a != nil {
			for _, c := range a.ToolCalls {
				pending[*c.GetID()] = true
			}
		}
		if tool := entry.Message.OfTool; tool != nil {
			if !pending[tool.ToolCallID] {
				t.Fatal("orphaned tool result")
			}
			delete(pending, tool.ToolCallID)
		}
	}
	if len(pending) != 0 {
		t.Fatal("tool calls were separated from their results")
	}
}

func TestModelCompactionDoesNotTrimCurrentTurnOrSendOversize(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		http.Error(w, "unexpected model call", http.StatusBadRequest)
	}))
	defer server.Close()
	s := NewSession(t.TempDir(), Config{Module: ModelConfig{
		BaseUrl: server.URL, Models: []string{"test"}, IsChatModel: true, ContextMaxBytes: 65536,
	}}, nil, nil)
	defer s.Close()
	_, err := s.PostContext(context.Background(), strings.Repeat("current", 10000), "test", nil)
	if err == nil || !strings.Contains(err.Error(), "请求未发送") {
		t.Fatalf("oversized current turn must fail explicitly: %v", err)
	}
	if calls.Load() != 0 {
		t.Fatal("oversized protected turn reached provider")
	}
}

func TestModelCompactionOmitsOnlyOlderCurrentObservations(t *testing.T) {
	entries := []MessageEntry{
		{Message: Message(openai.DeveloperMessage("safety rules"))},
		{Message: Message(openai.UserMessage("current device test"))},
	}
	add := func(id int, name, output string) {
		pair := historyPair(t, id, output)
		pair[0].Message.OfAssistant.ToolCalls[0].OfFunction.Function.Name = name
		entries = append(entries, pair...)
	}
	for i := 1; i <= 30; i++ {
		add(i, "android-mcp_observe_ui", strings.Repeat("old snapshot ", 2000))
	}
	add(31, "android-mcp_get_subtree", strings.Repeat("old subtree ", 1000))
	add(32, "android-mcp_act_node", strings.Repeat("action result ", 1000))
	add(33, "android-mcp_observe_ui", "error: "+strings.Repeat("observation error ", 200))
	add(34, "android-mcp_observe_ui", "latest observation")
	add(35, "android-mcp_get_subtree", "latest subtree")
	for i := 36; i <= 45; i++ {
		add(i, "playwright_browser_snapshot", strings.Repeat("old browser snapshot ", 1000))
	}
	add(46, "playwright_browser_click", strings.Repeat("browser action result ", 200))
	add(47, "playwright_browser_snapshot", "error: "+strings.Repeat("browser snapshot error ", 200))
	add(49, "playwright_browser_snapshot", strings.Repeat("small snapshot ", 60))
	add(48, "playwright_browser_snapshot", "latest browser snapshot")
	add(50, "playwright_browser_find", strings.Repeat("old page finding ", 200))
	add(51, "playwright_browser_find", "latest page finding")
	before, err := json.Marshal(entries)
	if err != nil {
		t.Fatal(err)
	}
	workspace := newWorkspace(t.TempDir())
	client := newModelClient(workspace, "", "http://localhost", []string{"test"}, true)
	defer client.Close()
	if _, err := client.indexDb.Exec(createResponsesRuns); err != nil {
		t.Fatal(err)
	}
	tools := []ToolDefinition{}
	choice := openai.ChatCompletionToolChoiceOptionUnionParam{}
	snapshot := &Snapshot{message: &entries, tool: &tools, toolChoice: &choice}
	for _, mode := range []string{"chat", "responses"} {
		for _, budget := range []int{150000, 655360} {
			t.Run(fmt.Sprintf("%s/%d", mode, budget), func(t *testing.T) {
				var selected []MessageEntry
				var size int
				changed, err := compactModelContext(entries, budget, func(items []MessageEntry) (int, error) {
					selected = items
					var raw []byte
					var err error
					if mode == "chat" {
						request, e := client.chatRequest(snapshot, "test", items)
						if e != nil {
							return 0, e
						}
						raw, err = request.MarshalJSON()
					} else {
						request, _, e := client.responsesRequestWithEntries(snapshot, "test", items)
						if e != nil {
							return 0, e
						}
						raw, err = request.MarshalJSON()
					}
					size = len(raw)
					return size, err
				})
				if err != nil || !changed || size > budget-256 {
					t.Fatalf("compaction failed: changed=%v bytes=%d err=%v", changed, size, err)
				}
				byID := map[string]string{}
				for _, entry := range selected {
					if tool := entry.Message.OfTool; tool != nil {
						byID[tool.ToolCallID] = tool.Content.OfString.Value
					}
				}
				if len(byID) != 51 || !strings.Contains(byID["call-1"], "省略了本轮较早的页面观察结果") ||
					!strings.Contains(byID["call-31"], "省略了本轮较早的页面观察结果") ||
					byID["call-32"] != strings.Repeat("action result ", 1000) ||
					byID["call-33"] != "error: "+strings.Repeat("observation error ", 200) ||
					byID["call-34"] != "latest observation" || byID["call-35"] != "latest subtree" ||
					!strings.Contains(byID["call-36"], "省略了本轮较早的页面观察结果") ||
					byID["call-46"] != strings.Repeat("browser action result ", 200) ||
					byID["call-47"] != "error: "+strings.Repeat("browser snapshot error ", 200) ||
					!strings.Contains(byID["call-49"], "省略了本轮较早的页面观察结果") ||
					byID["call-48"] != "latest browser snapshot" ||
					!strings.Contains(byID["call-50"], "省略了本轮较早的页面观察结果") ||
					byID["call-51"] != "latest page finding" {
					t.Fatal("current action, error, newest observation or tool pairing was not preserved")
				}
			})
		}
	}
	after, err := json.Marshal(entries)
	if err != nil || string(before) != string(after) {
		t.Fatal("current session history was modified")
	}
}

func TestModelCompactionRejectsOversizedLatestObservation(t *testing.T) {
	pair := historyPair(t, 1, strings.Repeat("latest", 20000))
	pair[0].Message.OfAssistant.ToolCalls[0].OfFunction.Function.Name = "android-mcp_observe_ui"
	entries := append([]MessageEntry{{Message: Message(openai.UserMessage("current task"))}}, pair...)
	_, err := compactModelContext(entries, 65536, func(items []MessageEntry) (int, error) {
		raw, err := json.Marshal(items)
		return len(raw), err
	})
	if err == nil || !strings.Contains(err.Error(), "请求未发送") {
		t.Fatalf("oversized latest observation must fail explicitly: %v", err)
	}
}

func TestModelCompactionDoesNotSplitAcrossUserBoundary(t *testing.T) {
	pair := historyPair(t, 12, "completed after the latest user request")
	entries := []MessageEntry{
		{Message: Message(openai.DeveloperMessage("rules"))},
		{Message: Message(openai.UserMessage(strings.Repeat("earlier", 30000)))},
		{Message: Message(openai.UserMessage("old request"))},
		pair[0],
		{Message: Message(openai.UserMessage("latest request"))},
		pair[1],
	}
	var selected []MessageEntry
	changed, err := compactModelContext(entries, 65536, func(items []MessageEntry) (int, error) {
		selected = items
		raw, err := json.Marshal(items)
		return len(raw), err
	})
	if err != nil || !changed {
		t.Fatalf("compaction failed: %v", err)
	}
	foundOld := false
	for _, entry := range selected {
		if entry.Message.OfUser != nil && entry.Message.OfUser.Content.OfString.Value == "old request" {
			foundOld = true
		}
	}
	if !foundOld {
		t.Fatal("omitted the originating call while retaining its later tool result")
	}
}

func TestModelCompactionSendsBoundedChatRequest(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		var body json.RawMessage
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Error(err)
		}
		if len(body) > 160000 || !strings.Contains(string(body), "current live QA status") ||
			!strings.Contains(string(body), "不得自动重放未知操作") {
			t.Error("provider received oversized or unsafe request")
		}
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, "data: {\"id\":\"test\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"safe test\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
	}))
	defer server.Close()
	s := NewSession(t.TempDir(), Config{Module: ModelConfig{
		BaseUrl: server.URL, Models: []string{"test"}, IsChatModel: true, ContextMaxBytes: 160000,
	}}, nil, nil)
	defer s.Close()
	for _, entry := range compactionHistory(t, 12) {
		s.before(entry)
	}
	before, _ := json.Marshal(*s.contextData.Message())
	_, err := s.runModel(context.Background(), "test", nil)
	if err != nil || calls.Load() != 1 {
		t.Fatalf("model request: calls=%d err=%v", calls.Load(), err)
	}
	after, _ := json.Marshal(*s.contextData.Message())
	if string(before) != string(after) {
		t.Fatal("sending compacted context modified session history")
	}
}

func TestModelCompactionLeavesSmallRequestsUnchanged(t *testing.T) {
	entries := []MessageEntry{
		{Message: Message(openai.DeveloperMessage("rules"))},
		{Message: Message(openai.UserMessage("hello"))},
	}
	var final []MessageEntry
	changed, err := compactModelContext(entries, 65536, func(items []MessageEntry) (int, error) {
		final = items
		raw, err := json.Marshal(items)
		return len(raw), err
	})
	if err != nil || changed || &final[0] != &entries[0] {
		t.Fatalf("small request changed: %v %v", changed, err)
	}
}

func TestModelCompactionBothRequestFormats(t *testing.T) {
	entries := compactionHistory(t, 12)
	workspace := newWorkspace(t.TempDir())
	client := newModelClient(workspace, "", "http://localhost", []string{"test"}, true)
	defer client.Close()
	if _, err := client.indexDb.Exec(createResponsesRuns); err != nil {
		t.Fatal(err)
	}
	tools := []ToolDefinition{}
	choice := openai.ChatCompletionToolChoiceOptionUnionParam{}
	snapshot := &Snapshot{message: &entries, tool: &tools, toolChoice: &choice}
	for _, mode := range []string{"chat", "responses"} {
		t.Run(mode, func(t *testing.T) {
			var body []byte
			compacted, err := compactModelContext(entries, 100000, func(items []MessageEntry) (int, error) {
				if mode == "chat" {
					r, err := client.chatRequest(snapshot, "test", items)
					if err != nil {
						return 0, err
					}
					body, err = r.MarshalJSON()
					return len(body), err
				}
				r, _, err := client.responsesRequestWithEntries(snapshot, "test", items)
				if err != nil {
					return 0, err
				}
				body, err = r.MarshalJSON()
				return len(body), err
			})
			if err != nil || !compacted || len(body) > 100000-256 ||
				!strings.Contains(string(body), "current live QA status") ||
				!strings.Contains(string(body), "current task") {
				t.Fatalf("%s compaction failed: compacted=%v bytes=%d error=%v", mode, compacted, len(body), err)
			}
		})
	}
}

func TestModelCompactionReadOnlyHistoricalRequest(t *testing.T) {
	dir := os.Getenv("MAX_QA_COMPACTION_HISTORY_DIR")
	if dir == "" {
		t.Skip("set MAX_QA_COMPACTION_HISTORY_DIR to inspect an existing failed request offline")
	}
	db, err := sql.Open("sqlite", "file:"+filepath.Join(dir, "model_logs.db")+"?mode=ro")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	var raw []byte
	if err := db.QueryRow("SELECT request FROM model_logs ORDER BY id DESC LIMIT 1").Scan(&raw); err != nil {
		t.Fatal(err)
	}
	var recorded struct {
		Model    string                                `json:"model"`
		Messages []json.RawMessage                     `json:"messages"`
		Tools    []openai.ChatCompletionToolUnionParam `json:"tools"`
	}
	if err := json.Unmarshal(raw, &recorded); err != nil {
		t.Fatal(err)
	}
	entries := make([]MessageEntry, 0, len(recorded.Messages))
	for i, rawMessage := range recorded.Messages {
		var message openai.ChatCompletionMessageParamUnion
		if err := json.Unmarshal(rawMessage, &message); err != nil {
			t.Fatalf("decode historical message %d: %v", i, err)
		}
		entries = append(entries, MessageEntry{ID: int64(i + 1), Message: Message(message)})
	}
	toolDefinitions := make([]ToolDefinition, len(recorded.Tools))
	for i, tool := range recorded.Tools {
		toolDefinitions[i] = ToolDefinition(tool)
	}
	choice := openai.ChatCompletionToolChoiceOptionUnionParam{}
	snapshot := &Snapshot{message: &entries, tool: &toolDefinitions, toolChoice: &choice}
	client := &ModelClient{workspace: &Workspace{sessionDir: dir, sessionUserDir: filepath.Join(dir, "user")}}
	var output []byte
	var selected []MessageEntry
	changed, err := compactModelContext(entries, 0, func(items []MessageEntry) (int, error) {
		selected = items
		request, err := client.chatRequest(snapshot, recorded.Model, items)
		if err != nil {
			return 0, err
		}
		output, err = request.MarshalJSON()
		return len(output), err
	})
	if err != nil || !changed || len(output) > defaultContextMaxBytes-256 {
		t.Fatalf("historical offline compaction failed: changed=%v bytes=%d err=%v", changed, len(output), err)
	}
	lastUser := -1
	for i := len(entries) - 1; i >= 0; i-- {
		if entries[i].Message.OfUser != nil {
			lastUser = i
			break
		}
	}
	if lastUser < 0 || len(selected) < len(entries)-lastUser {
		t.Fatal("current user turn missing")
	}
	before, err := json.Marshal(entries[lastUser:])
	if err != nil {
		t.Fatal(err)
	}
	after, err := json.Marshal(selected[len(selected)-(len(entries)-lastUser):])
	if err != nil || string(before) != string(after) {
		t.Fatal("current user turn or its tool results changed")
	}
	t.Logf("historical request %d bytes -> %d bytes, %d -> %d messages; current turn unchanged; no model or device called",
		len(raw), len(output), len(entries), len(selected))
}

func TestModelCompactionLeavesHeadroom(t *testing.T) {
	// 压到刚好贴着上限会让下一轮立刻再次压缩，每轮都换前缀、缓存全废。
	// 这里确认压完之后确实留出了余量（目标为预算的 3/5）。
	entries := compactionHistory(t, 12)
	var selected []MessageEntry
	changed, err := compactModelContext(entries, 100000, func(items []MessageEntry) (int, error) {
		selected = items
		raw, err := json.Marshal(items)
		return len(raw), err
	})
	if err != nil || !changed {
		t.Fatalf("compaction: changed=%v err=%v", changed, err)
	}
	raw, err := json.Marshal(selected)
	if err != nil {
		t.Fatal(err)
	}
	target := (100000 - 256) * compactTargetNumerator / compactTargetDenominator
	if len(raw) > target {
		t.Fatalf("压缩后 %d 字节，仍高于目标 %d 字节，没有留出余量", len(raw), target)
	}
}
