package core

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"

	"github.com/openai/openai-go/v3"
)

func historyPair(t *testing.T, id int, output string) []MessageEntry {
	t.Helper()
	callID := fmt.Sprintf("call-%d", id)
	raw, err := json.Marshal(map[string]any{
		"role": "assistant", "tool_calls": []any{map[string]any{
			"id": callID, "type": "function",
			"function": map[string]any{"name": "android-mcp_list_devices", "arguments": `{"timeout_seconds":"60"}`},
		}},
	})
	if err != nil {
		t.Fatal(err)
	}
	var message openai.ChatCompletionMessageParamUnion
	if err := json.Unmarshal(raw, &message); err != nil {
		t.Fatal(err)
	}
	return []MessageEntry{
		{ID: int64(id * 2), Role: "assistant", Message: Message(message)},
		{ID: int64(id*2 + 1), Role: "tool", Message: Message(openai.ToolMessage(output, callID))},
	}
}

func TestModelHistoryFolds58FailedRetriesWithoutChangingHistory(t *testing.T) {
	var history []MessageEntry
	for i := 0; i < 58; i++ {
		history = append(history, historyPair(t, i, "error: unexpected additional properties [timeout_seconds]")...)
	}
	before, _ := json.Marshal(history)
	input := modelHistory(history)
	if len(input) != 3 || input[0].ID != history[0].ID || input[1].ID != history[1].ID ||
		!strings.Contains(input[2].Message.OfAssistant.Content.OfString.Value, "58 次") {
		t.Fatalf("failed retry history was not safely folded: %d messages", len(input))
	}
	after, _ := json.Marshal(history)
	if string(before) != string(after) {
		t.Fatal("persisted history was modified")
	}
	if len(modelHistory(input)) != 3 {
		t.Fatal("folding not idempotent")
	}
}

func TestModelHistoryPreservesSuccessDifferentErrorsAndUserBoundaries(t *testing.T) {
	for _, mode := range []string{"success", "different-errors", "user-boundary", "two-failures"} {
		t.Run(mode, func(t *testing.T) {
			var history []MessageEntry
			count := 3
			if mode == "two-failures" {
				count = 2
			}
			for i := 0; i < count; i++ {
				output := "error: unchanged"
				if mode == "success" {
					output = "device ready"
				} else if mode == "different-errors" {
					output = fmt.Sprintf("error: %d", i)
				}
				history = append(history, historyPair(t, i, output)...)
				if mode == "user-boundary" {
					history = append(history, MessageEntry{Role: "user", Message: Message(openai.UserMessage("retry authorized"))})
				}
			}
			if len(modelHistory(history)) != len(history) {
				t.Fatal("distinct or successful evidence was collapsed")
			}
		})
	}
}
