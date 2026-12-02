package logviewer

import (
	"encoding/json"
	"reflect"
	"strings"
	"testing"
)

func compactionTestRound(t *testing.T, messages []Message, calls ...ToolCall) *parsedRound {
	t.Helper()
	round := &parsedRound{summary: RoundSummary{ID: 1}, messages: messages, validRequest: true}
	if err := round.parseResponse(responseJSON(toolCallMessage(t, calls...), false)); err != nil {
		t.Fatal(err)
	}
	return round
}

func testMessages(t *testing.T, contents ...string) []Message {
	t.Helper()
	messages := make([]Message, 0, len(contents))
	for index, content := range contents {
		raw, err := json.Marshal(map[string]string{"role": "user", "content": content})
		if err != nil {
			t.Fatal(err)
		}
		message, err := parseMessage(raw, index+1)
		if err != nil {
			t.Fatal(err)
		}
		messages = append(messages, message)
	}
	return messages
}

func TestDiffMessages(t *testing.T) {
	tests := []struct {
		name    string
		before  []string
		after   []string
		removed []int
		added   []int
	}{
		{"empty", nil, nil, []int{}, []int{}},
		{"initial", nil, []string{"rules", "task"}, []int{}, []int{0, 1}},
		{"append", []string{"rules", "task"}, []string{"rules", "task", "answer"}, []int{}, []int{2}},
		{"compact", []string{"rules", "task", "call", "result"}, []string{"rules", "compact", "continuation"}, []int{1, 2, 3}, []int{1, 2}},
		{"equal count replacement", []string{"rules", "old"}, []string{"rules", "new"}, []int{1}, []int{1}},
		{"growth can still remove", []string{"rules", "old"}, []string{"rules", "new", "more"}, []int{1}, []int{1, 2}},
		{"duplicate occurrence", []string{"rules", "same", "same", "tail"}, []string{"rules", "same", "tail"}, []int{2}, []int{}},
		{"reorder", []string{"a", "b"}, []string{"b", "a"}, []int{0}, []int{1}},
		{"remove all", []string{"a", "b"}, nil, []int{0, 1}, []int{}},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			delta := diffMessages(testMessages(t, tt.before...), testMessages(t, tt.after...))
			if !reflect.DeepEqual(delta.removed, tt.removed) || !reflect.DeepEqual(delta.added, tt.added) {
				t.Fatalf("diff = removed %v, added %v; want %v, %v", delta.removed, delta.added, tt.removed, tt.added)
			}
		})
	}
}

func TestMessageCanonicalizationAndMultimodalContent(t *testing.T) {
	first, err := parseMessage(json.RawMessage(`{"role":"assistant","content":null,"tool_calls":[{"id":"x","function":{"name":"work","arguments":"{}"},"type":"function"}]}`), 1)
	if err != nil {
		t.Fatal(err)
	}
	second, err := parseMessage(json.RawMessage(`{"tool_calls":[{"type":"function","function":{"arguments":"{}","name":"work"},"id":"x"}],"content":null,"role":"assistant"}`), 1)
	if err != nil {
		t.Fatal(err)
	}
	if first.key != second.key || len(diffMessages([]Message{first}, []Message{second}).removed) != 0 {
		t.Fatal("JSON object key ordering must not create false removals")
	}
	message, err := parseMessage(json.RawMessage(`{"role":"user","content":[{"type":"text","text":"你好"},{"type":"image_url","image_url":{"url":"https://example.invalid/private.png"}}]}`), 1)
	if err != nil {
		t.Fatal(err)
	}
	if message.Content != "你好\n"+`{"type":"image_url","image_url":{"url":"https://example.invalid/private.png"}}` {
		t.Fatalf("multimodal content lost: %s", message.Content)
	}
}

func TestCompactionRequiresObservedSuccess(t *testing.T) {
	rejection := "工作记录维护遇到了一些错误：\r\n第1条操作的 ID 无效\r\n工作记录维护与上下文裁剪未执行！"
	for _, tt := range []struct {
		name         string
		result       string
		callID       string
		continuation string
		wantStatus   string
		confirmed    bool
	}{
		{"success", "continue", "compact-1", "continue", "confirmed", true},
		{"failed", "error: compact failed", "compact-1", "continue", "failed", false},
		{"batch rejected without error prefix", rejection, "compact-1", "continue", "failed", false},
		{"mismatched ID", "continue", "other", "continue", "unobserved", false},
		{"unverified result", "true", "compact-1", "continue", "returned", false},
		{"continuation resembles error", "error: review previous failure", "compact-1", "error: review previous failure", "confirmed", true},
		{"continuation resembles rejection", rejection, "compact-1", rejection, "confirmed", true},
	} {
		t.Run(tt.name, func(t *testing.T) {
			args, err := json.Marshal(map[string]string{"continuation": tt.continuation})
			if err != nil {
				t.Fatal(err)
			}
			previous := compactionTestRound(t, testMessages(t, "rules", "old"),
				ToolCall{ID: "compact-1", Name: "context.maintain", Arguments: string(args)})
			raw, err := json.Marshal(map[string]string{"role": "tool", "tool_call_id": tt.callID, "content": tt.result})
			if err != nil {
				t.Fatal(err)
			}
			result, err := parseMessage(raw, 2)
			if err != nil {
				t.Fatal(err)
			}
			current := &parsedRound{messages: append(testMessages(t, "rules"), result), validRequest: true}
			summary, _, evidence := compareRounds(previous, current)
			if summary.Confirmed != tt.confirmed || len(evidence) != 1 || evidence[0].Status != tt.wantStatus {
				t.Fatalf("summary = %+v, evidence = %+v", summary, evidence)
			}
			execution := toolExecutions(previous, current)[0]
			if tt.confirmed && execution.Status != "returned" {
				t.Fatalf("a matching continuation is not an execution error: %+v", execution)
			}
			if tt.wantStatus == "failed" && execution.Status != "error" {
				t.Fatalf("execution and compaction must agree on failure: %+v", execution)
			}
		})
	}
}

func TestCompactionWithoutNewRemovalEvidence(t *testing.T) {
	result, err := parseMessage(json.RawMessage(`{"role":"tool","tool_call_id":"compact-1","content":"continue"}`), 2)
	if err != nil {
		t.Fatal(err)
	}
	for _, retainedResult := range []bool{false, true} {
		t.Run(map[bool]string{false: "no removals", true: "old tool result is not new evidence"}[retainedResult], func(t *testing.T) {
			before := testMessages(t, "rules")
			after := append(testMessages(t, "rules"), result)
			wantStatus := "returned"
			if retainedResult {
				before = append(before, result)
				before = append(before, testMessages(t, "removed")[0])
				wantStatus = "unobserved"
			}
			previous := compactionTestRound(t, before, ToolCall{
				ID: "compact-1", Name: "context.maintain", Arguments: `{"continuation":"continue"}`,
			})
			current := &parsedRound{messages: after, validRequest: true}
			summary, _, evidence := compareRounds(previous, current)
			if summary.Confirmed || evidence[0].Status != wantStatus {
				t.Fatalf("must not infer a successful compaction: %+v, %+v", summary, evidence)
			}
		})
	}
}

func TestMaintenanceArgumentsAndContinuations(t *testing.T) {
	for _, tt := range []struct {
		name           string
		arguments      string
		result         string
		status         string
		argumentsError bool
	}{
		{"empty continuation", `{"continuation":""}`, "", "returned", true},
		{"omitted continuation", `{"actions":[]}`, "", "returned", true},
		{"null continuation", `{"continuation":null}`, "", "returned", true},
		{"whitespace continuation", `{"continuation":" \t\r\n"}`, " \t\r\n", "returned", true},
		{"Unicode whitespace continuation", `{"continuation":"\u00a0\u3000\u0085"}`, "\u00a0\u3000\u0085", "returned", true},
		{"malformed arguments", `{`, "error: invalid arguments", "failed", true},
		{"wrong continuation type", `{"continuation":false}`, "error: invalid arguments", "failed", true},
		{"missing actions", `{"continuation":"next"}`, "next", "confirmed", false},
		{"null actions", `{"actions":null,"continuation":"next"}`, "next", "confirmed", false},
		{"empty actions", `{"actions":[],"continuation":"next"}`, "next", "confirmed", false},
		{"preserves surrounding whitespace", `{"continuation":" \nnext\t "}`, " \nnext\t ", "confirmed", false},
		{"BOM is not Go whitespace", `{"continuation":"\ufeff"}`, "\ufeff", "confirmed", false},
		{"wrong actions type", `{"actions":"append","continuation":"next"}`, "error: invalid arguments", "failed", true},
		{"unknown operation", `{"actions":[{"op":"move","content":"saved"}],"continuation":"next"}`, "next", "returned", true},
		{"missing append content", `{"actions":[{"op":"append"}],"continuation":"next"}`, "next", "returned", true},
		{"missing update ID", `{"actions":[{"op":"update","content":"saved"}],"continuation":"next"}`, "next", "returned", true},
		{"missing delete ID", `{"actions":[{"op":"delete"}],"continuation":"next"}`, "next", "returned", true},
		{"empty update content", `{"actions":[{"op":"update","id":1,"content":""}],"continuation":"next"}`, "next", "returned", true},
		{"wrong ID type", `{"actions":[{"op":"delete","id":1.5}],"continuation":"next"}`, "error: invalid arguments", "failed", true},
		{"update after delete", `{"actions":[{"op":"delete","id":1},{"op":"update","id":1,"content":"saved"}],"continuation":"next"}`, "next", "returned", true},
		{"repeated delete", `{"actions":[{"op":"delete","id":1},{"op":"delete","id":1}],"continuation":"next"}`, "next", "returned", true},
		{"append does not restore deleted ID", `{"actions":[{"op":"delete","id":1},{"op":"append","content":"new"},{"op":"delete","id":1}],"continuation":"next"}`, "next", "returned", true},
		{"repeated updates preserve order", `{"actions":[{"op":"update","id":1,"content":"first"},{"op":"update","id":1,"content":"second"}],"continuation":"next"}`, "next", "confirmed", false},
		{"update then delete", `{"actions":[{"op":"update","id":1,"content":"saved"},{"op":"delete","id":1}],"continuation":"next"}`, "next", "confirmed", false},
		{"content may be whitespace", `{"actions":[{"op":"append","content":"  "}],"continuation":"next"}`, "next", "confirmed", false},
	} {
		t.Run(tt.name, func(t *testing.T) {
			previous := &parsedRound{
				summary: RoundSummary{ID: 1}, messages: testMessages(t, "rules", "old"), validRequest: true,
			}
			call := ToolCall{ID: "memory-1", Name: "context.maintain", Arguments: tt.arguments}
			if err := previous.parseResponse(responseJSON(toolCallMessage(t, call), false)); err != nil {
				t.Fatal(err)
			}
			result, err := parseMessage(json.RawMessage(toolResultMessage(t, call.ID, tt.result)), 2)
			if err != nil {
				t.Fatal(err)
			}
			current := &parsedRound{messages: append(testMessages(t, "rules"), result), validRequest: true}
			summary, _, evidence := compareRounds(previous, current)
			if len(evidence) != 1 || evidence[0].Status != tt.status || summary.Confirmed != (tt.status == "confirmed") ||
				len(evidence[0].Results) != 1 || evidence[0].Results[0].Content != tt.result ||
				(evidence[0].ArgumentsError != "") != tt.argumentsError || evidence[0].Arguments != tt.arguments {
				t.Fatalf("maintenance arguments and returns must follow the current implementation: %+v, %+v", summary, evidence)
			}
		})
	}
}

func TestCompactionRejectsAmbiguousResults(t *testing.T) {
	call := ToolCall{ID: "memory-1", Name: "context.maintain", Arguments: `{"continuation":"next"}`}
	result, err := parseMessage(json.RawMessage(toolResultMessage(t, call.ID, "next")), 2)
	if err != nil {
		t.Fatal(err)
	}
	for _, tt := range []struct {
		name    string
		calls   []ToolCall
		results []Message
		count   int
	}{
		{"duplicate maintenance IDs", []ToolCall{call, call}, []Message{result}, 2},
		{"ID shared with another tool", []ToolCall{call, {ID: call.ID, Name: "work.run", Arguments: "{}"}}, []Message{result}, 1},
		{"multiple new returns", []ToolCall{call}, []Message{result, result}, 1},
	} {
		t.Run(tt.name, func(t *testing.T) {
			previous := compactionTestRound(t, testMessages(t, "rules", "old"), tt.calls...)
			current := &parsedRound{messages: append(testMessages(t, "rules"), tt.results...), validRequest: true}
			summary, _, evidence := compareRounds(previous, current)
			if summary.Confirmed || len(evidence) != tt.count {
				t.Fatalf("ambiguous IDs must not confirm compaction: %+v, %+v", summary, evidence)
			}
			for _, item := range evidence {
				if item.Status != "ambiguous" || !strings.Contains(item.Note, "ID") {
					t.Fatalf("ambiguity must be explicit: %+v", item)
				}
			}
		})
	}
}

func TestCompactionReturnRequiresRecordedString(t *testing.T) {
	for _, content := range []string{"", `,"content":null`, `,"content":[]`, `,"content":[{"type":"text","text":"continue"}]`, `,"content":true`, `,"content":123`} {
		t.Run(content, func(t *testing.T) {
			previous := compactionTestRound(t, testMessages(t, "rules", "old"),
				ToolCall{ID: "memory-1", Name: "context.maintain", Arguments: `{"continuation":"continue"}`})
			raw := `{"role":"tool","tool_call_id":"memory-1"` + content + `}`
			message, err := parseMessage(json.RawMessage(raw), 2)
			if err != nil {
				t.Fatal(err)
			}
			current := &parsedRound{messages: append(testMessages(t, "rules"), message), validRequest: true}
			summary, _, evidence := compareRounds(previous, current)
			if summary.Confirmed || len(evidence) != 1 || evidence[0].Status != "returned" ||
				!strings.Contains(evidence[0].Note, "content") {
				t.Fatalf("a text projection must not fabricate a current string return: %+v, %+v", summary, evidence)
			}
		})
	}
}
