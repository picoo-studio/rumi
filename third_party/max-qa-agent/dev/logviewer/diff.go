package logviewer

import (
	"encoding/json"
	"errors"
	"fmt"
	"strings"
)

type ChangeSummary struct {
	PreviousID       int64 `json:"previous_id"`
	PreviousMessages int   `json:"previous_messages"`
	CurrentMessages  int   `json:"current_messages"`
	Retained         int   `json:"retained"`
	Added            int   `json:"added"`
	Removed          int   `json:"removed"`
	BeforeChars      int   `json:"before_chars"`
	AfterChars       int   `json:"after_chars"`
	RemovedChars     int   `json:"removed_chars"`
	AddedChars       int   `json:"added_chars"`
	Confirmed        bool  `json:"confirmed"`
}

type MaintenanceAction struct {
	Op      string `json:"op"`
	ID      int    `json:"id,omitempty"`
	Content string `json:"content,omitempty"`
}

type maintenanceArguments struct {
	Actions      []MaintenanceAction `json:"actions"`
	Continuation string              `json:"continuation"`
}

type CompactionEvidence struct {
	CallID         string              `json:"call_id"`
	ToolName       string              `json:"tool_name"`
	Continuation   string              `json:"continuation"`
	Actions        []MaintenanceAction `json:"actions"`
	Arguments      string              `json:"arguments"`
	ArgumentsError string              `json:"arguments_error,omitempty"`
	Results        []Message           `json:"results"`
	Status         string              `json:"status"`
	Note           string              `json:"note,omitempty"`
}

type ChangeDetail struct {
	ChangeSummary
	RemovedMessages []Message            `json:"removed_messages"`
	Compactions     []CompactionEvidence `json:"compactions"`
}

type messageDelta struct {
	removed []int
	added   []int
}

func isContextMaintenance(name string) bool {
	return name == "context.maintain"
}

func parseMaintenanceArguments(call ToolCall) (maintenanceArguments, error) {
	arguments := maintenanceArguments{Actions: []MaintenanceAction{}}
	if err := json.Unmarshal([]byte(call.Arguments), &arguments); err != nil {
		return arguments, err
	}
	if strings.TrimSpace(arguments.Continuation) == "" {
		return arguments, errors.New("continuation 不能为空或仅包含空白")
	}
	deleted := make(map[int]int)
	for index, action := range arguments.Actions {
		if action.Op != "append" && action.Op != "update" && action.Op != "delete" {
			return arguments, fmt.Errorf("第%d条操作的 op 类型未知：%s", index+1, action.Op)
		}
		if action.Op != "append" && action.ID == 0 {
			return arguments, fmt.Errorf("第%d条操作缺少非零 id", index+1)
		}
		if action.Op != "delete" && action.Content == "" {
			return arguments, fmt.Errorf("第%d条操作的 content 不能为空", index+1)
		}
		if action.Op != "append" {
			if position, found := deleted[action.ID]; found {
				return arguments, fmt.Errorf("第%d条操作引用了第%d条操作已删除的 id=%d", index+1, position, action.ID)
			}
			if action.Op == "delete" {
				deleted[action.ID] = index + 1
			}
		}
	}
	if arguments.Actions == nil {
		arguments.Actions = []MaintenanceAction{}
	}
	return arguments, nil
}

func matchesCompactionResult(call ToolCall, result Message) bool {
	if !isContextMaintenance(call.Name) {
		return false
	}
	arguments, err := parseMaintenanceArguments(call)
	content, ok := stringToolContent(result)
	return err == nil && ok && content == arguments.Continuation
}

func stringToolContent(result Message) (string, bool) {
	var raw struct {
		Content *string `json:"content"`
	}
	if json.Unmarshal(result.Raw, &raw) != nil || raw.Content == nil {
		return "", false
	}
	return *raw.Content, true
}

func isMaintenanceRejection(call ToolCall, result Message) bool {
	return isContextMaintenance(call.Name) &&
		strings.HasPrefix(result.Content, "工作记录维护遇到了一些错误：") &&
		strings.HasSuffix(result.Content, "工作记录维护与上下文裁剪未执行！")
}

// Trim common edges before LCS; ordinary append-only rounds need no matrix.
func diffMessages(before, after []Message) messageDelta {
	prefix := 0
	for prefix < len(before) && prefix < len(after) && before[prefix].key == after[prefix].key {
		prefix++
	}
	endBefore, endAfter := len(before), len(after)
	for endBefore > prefix && endAfter > prefix && before[endBefore-1].key == after[endAfter-1].key {
		endBefore--
		endAfter--
	}
	n, m := endBefore-prefix, endAfter-prefix
	width := m + 1
	lcs := make([]int, (n+1)*width)
	for i := n - 1; i >= 0; i-- {
		for j := m - 1; j >= 0; j-- {
			if before[prefix+i].key == after[prefix+j].key {
				lcs[i*width+j] = lcs[(i+1)*width+j+1] + 1
			} else {
				lcs[i*width+j] = max(lcs[(i+1)*width+j], lcs[i*width+j+1])
			}
		}
	}
	delta := messageDelta{removed: []int{}, added: []int{}}
	i, j := 0, 0
	for i < n || j < m {
		if i < n && j < m && before[prefix+i].key == after[prefix+j].key {
			i++
			j++
		} else if i < n && (j == m || lcs[(i+1)*width+j] >= lcs[i*width+j+1]) {
			delta.removed = append(delta.removed, prefix+i)
			i++
		} else {
			delta.added = append(delta.added, prefix+j)
			j++
		}
	}
	return delta
}

func compareRounds(previous, current *parsedRound) (ChangeSummary, []Message, []CompactionEvidence) {
	delta := diffMessages(previous.messages, current.messages)
	markMessages(current.messages, delta)
	summary := ChangeSummary{
		PreviousID: previous.summary.ID, PreviousMessages: len(previous.messages),
		CurrentMessages: len(current.messages), Retained: len(previous.messages) - len(delta.removed),
		Added: len(delta.added), Removed: len(delta.removed),
		BeforeChars: previous.summary.ContextChars, AfterChars: current.summary.ContextChars,
	}
	removed := make([]Message, 0, len(delta.removed))
	for _, index := range delta.removed {
		message := previous.messages[index]
		message.Status = "removed"
		removed = append(removed, message)
		summary.RemovedChars += message.Characters
	}
	for _, index := range delta.added {
		summary.AddedChars += current.messages[index].Characters
	}
	evidence := make([]CompactionEvidence, 0, len(previous.summary.CompactionTools))
	if !previous.summary.CompactionRequested {
		return summary, removed, evidence
	}
	for _, execution := range toolExecutionsWithAdded(previous, current, delta.added) {
		call := execution.Call
		if execution.ChoicePosition != 0 || !isContextMaintenance(call.Name) {
			continue
		}
		arguments, err := parseMaintenanceArguments(call)
		item := CompactionEvidence{
			CallID: call.ID, ToolName: call.Name, Arguments: call.Arguments,
			Continuation: arguments.Continuation, Actions: arguments.Actions,
			Results: execution.Results, Status: "unobserved", Note: execution.Note,
		}
		if err != nil {
			item.ArgumentsError = err.Error()
		}
		switch execution.Status {
		case "error":
			item.Status = "failed"
		case "ambiguous":
			item.Status = "ambiguous"
		case "returned":
			item.Status = "returned"
			content, isString := stringToolContent(item.Results[0])
			matched := err == nil && isString && content == arguments.Continuation
			if !isString {
				item.Note = strings.TrimSpace(item.Note + " 当前维护工具返回字符串 content；此返回的 content 缺失、为 null 或不是字符串，不能用于确认裁剪。")
			}
			if matched && summary.Removed > 0 {
				item.Status = "confirmed"
				summary.Confirmed = true
			}
		}
		evidence = append(evidence, item)
	}
	return summary, removed, evidence
}

func markMessages(messages []Message, delta messageDelta) {
	for i := range messages {
		messages[i].Status = "retained"
	}
	for _, index := range delta.added {
		messages[index].Status = "added"
	}
}
