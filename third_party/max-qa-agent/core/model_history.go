package core

import (
	"encoding/json"
	"fmt"
	"strings"

	"github.com/openai/openai-go/v3"
)

// Keep the full persisted history, but do not feed a failed retry loop back to the model.
func modelHistory(entries []MessageEntry) []MessageEntry {
	active := make([]MessageEntry, 0, len(entries))
	for _, entry := range entries {
		if !entry.Removed {
			active = append(active, entry)
		}
	}
	result := make([]MessageEntry, 0, len(active))
	for i := 0; i < len(active); {
		key, action := failedToolPair(active, i)
		end := i + 2
		if key != "" {
			for end < len(active) {
				next, _ := failedToolPair(active, end)
				if next != key {
					break
				}
				end += 2
			}
			if count := (end - i) / 2; count >= 3 {
				result = append(result, active[i:i+2]...)
				result = append(result, MessageEntry{
					ID: -1, Role: "assistant", Timestamp: active[end-1].Timestamp,
					Message: Message(openai.AssistantMessage(fmt.Sprintf(
						"历史防循环摘要：工具 %s 曾连续 %d 次以相同参数调用并返回相同错误。上方保留首次完整失败，其余重复调用仅从模型输入省略，完整记录仍在会话历史中。没有任何一次因此通过验证；不得继续原样重试，应修正参数或报告阻塞。", action, count))),
				})
				i = end
				continue
			}
		}
		result = append(result, active[i])
		i++
	}
	return result
}

func failedToolPair(entries []MessageEntry, i int) (string, string) {
	if i+1 >= len(entries) {
		return "", ""
	}
	assistant := entries[i].Message.OfAssistant
	tool := entries[i+1].Message.OfTool
	if assistant == nil || tool == nil || len(assistant.ToolCalls) != 1 ||
		assistant.Content.OfString.Value != "" || len(assistant.Content.OfArrayOfContentParts) != 0 ||
		!strings.HasPrefix(tool.Content.OfString.Value, "error: ") {
		return "", ""
	}
	call := assistant.ToolCalls[0].OfFunction
	if call == nil || call.ID != tool.ToolCallID {
		return "", ""
	}
	var arguments any
	if err := json.Unmarshal([]byte(call.Function.Arguments), &arguments); err != nil {
		return "", ""
	}
	key, err := json.Marshal([]any{call.Function.Name, arguments, tool.Content.OfString.Value})
	if err != nil {
		return "", ""
	}
	return string(key), call.Function.Name
}
