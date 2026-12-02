package core

import (
	"encoding/json"
	"fmt"
	"strings"
	"time"
)

type LoopPlugin struct {
	pm          *PluginManager
	toolManager *ToolManager
}

type ToolCallResult struct {
	// Define the fields for the tool call here
	call   ToolCall
	result string
	index  int
}

func (c *LoopPlugin) OnToolCall(index int, toolCall ToolCall) ToolCallResult {
	// Call the tool using the tool manager

	result, err := c.toolManager.CallContext(
		c.toolManager.Context(),
		toolCall.Function.Name,
		toolCall.ID,
		c.toolManager.Workspace().Encode(toolCall.Function.Arguments),
		30*time.Second,
	)

	// Implement the logic for handling tool calls here
	// For now, just send a dummy result to the channel
	if err != nil {
		errorText := "error: " + err.Error()
		if result == "" {
			result = errorText
		} else {
			result = errorText + "\n" + result
		}
		if reference := c.errorKnowledge(toolCall, err); reference != "" {
			result += "\n" + reference
		}
	}
	return ToolCallResult{
		call:   toolCall,
		result: c.toolManager.Workspace().Decode(result),
		index:  index,
	}
}

func (c *LoopPlugin) errorKnowledge(call ToolCall, toolErr error) string {
	tm := c.toolManager
	if tm.audit == nil || tm.tools["knowledge"] == nil || tm.executionErr != nil ||
		strings.HasPrefix(call.Function.Name, "knowledge_") || strings.HasPrefix(call.Function.Name, "qa_") {
		return ""
	}
	project := tm.audit.Project()
	if !knowledgeName(project) {
		return ""
	}
	code := ""
	for _, known := range []string{"STALE_SNAPSHOT", "ACTION_NOT_SUPPORTED", "PATH_OUTSIDE_WORKDIR"} {
		if strings.Contains(toolErr.Error(), known) {
			code = known
			break
		}
	}
	if code == "" {
		return ""
	}
	if tm.errorSearches == nil {
		tm.errorSearches = make(map[string]bool)
	}
	key := project + "\x00" + code
	if tm.errorSearches[key] {
		return ""
	}
	tm.errorSearches[key] = true
	args, err := json.Marshal(map[string]string{"project": project, "query": code})
	if err != nil {
		return fmt.Sprintf("宿主错误知识检索未完成：%v", err)
	}
	result, err := tm.CallContext(tm.Context(), "knowledge_search", "host-error-"+call.ID, string(args), 5*time.Second)
	if err != nil {
		return fmt.Sprintf("宿主错误知识检索失败：%v；不要假定已有可用解法。", err)
	}
	text := fmt.Sprintf("宿主按错误码 %s 检索同项目已发布知识（仅供参考，须核对当前状态，不得自动重放未知副作用）：\n%s", code, result)
	var hits []knowledgeExcerpt
	if err := json.Unmarshal([]byte(result), &hits); err != nil {
		return text + "\n知识检索结果无法解析；请手动核对来源。"
	}
	for _, hit := range hits {
		if hit.Project != project || !strings.HasPrefix(hit.File, "experience-") ||
			!knowledgeName(hit.File) || hit.NextLine == 0 {
			continue
		}
		for i := 0; i < 2 && hit.NextLine > 0; i++ {
			args, err := json.Marshal(map[string]any{"project": project, "file": hit.File,
				"offset": hit.NextLine, "column": hit.NextColumn})
			if err != nil {
				return text + "\n知识后续片段参数生成失败：" + err.Error()
			}
			page, err := tm.CallContext(tm.Context(), "knowledge_read",
				fmt.Sprintf("host-error-%s-page-%d", call.ID, i), string(args), 5*time.Second)
			if err != nil {
				return text + "\n知识后续片段读取失败：" + err.Error()
			}
			var next knowledgeExcerpt
			if err := json.Unmarshal([]byte(page), &next); err != nil || next.Project != project ||
				next.File != hit.File || next.SHA256 != hit.SHA256 {
				return text + "\n知识后续片段无法核对或来源已改变；请重新检索。"
			}
			text += "\n相关经验后续片段：" + page
			hit = next
		}
		break
	}
	return text
}

func (c *LoopPlugin) OnAssistant(sn *Snapshot, msg MessageEntry, resp ModelResponse, readOnly bool) *[]MessageEntry {
	// Implement the logic for handling assistant messages here
	if resp.Choices != nil && len(resp.Choices) > 0 && !readOnly {
		callTools := resp.Choices[0].Message.ToolCalls
		result := make([]ToolCallResult, len(callTools))
		for index, toolCall := range callTools {
			result[index] = c.OnToolCall(index, ToolCall(toolCall))
		}
		resultEntries := make([]MessageEntry, len(result))
		for i, toolCallResult := range result {
			resultEntries[i] = sn.NewToolMsg(toolCallResult.result, toolCallResult.call.ID)
		}
		return &resultEntries
	}
	return nil
}

func (c *LoopPlugin) OnRelease(sn *Snapshot) {
	// Implement the logic for handling release here
}

func (c *LoopPlugin) OnMessage(sn *Snapshot, msg MessageEntry) {
	// Implement the logic for handling incoming messages here
}

func (c *LoopPlugin) OnRecovery(sn *Snapshot) {
	// Implement the logic for handling recovery here
}

func LoopPluginProvider(pm *PluginManager) Plugin {
	return &LoopPlugin{
		pm:          pm,
		toolManager: pm.ToolManager(),
	}
}
