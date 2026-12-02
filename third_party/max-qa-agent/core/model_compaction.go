package core

import (
	"fmt"
	"strings"
	"unicode/utf8"

	"github.com/openai/openai-go/v3"
)

const defaultContextMaxBytes = 768 << 10
const oldToolExcerptBytes = 2048

func isPageObservation(name string) bool {
	switch name {
	case "android-mcp_observe_ui", "android-mcp_get_subtree", "playwright_browser_snapshot", "playwright_browser_find":
		return true
	default:
		return false
	}
}

// compactTargetRatio 是压缩后希望落到的位置（相对预算的比例，分子/分母）。
//
// 只压到「刚好不超预算」会让上下文长期贴着上限：每轮多一点就触发一次压缩，
// 而压缩会砍掉开头的旧轮次——前缀一变，供应商侧的前缀缓存就整段作废，等于
// 每轮按全价重买一次。留出四成余量后，压缩从「每轮」变成「每十几轮」，
// 轮次之间前缀连续，缓存才真正命中。
const compactTargetNumerator = 3
const compactTargetDenominator = 5

// compactModelContext measures the actual provider payload; it never mutates
// the persisted entries or splits a user turn and its tool-call pairs.
func compactModelContext(entries []MessageEntry, limit int, measure func([]MessageEntry) (int, error)) (bool, error) {
	if limit == 0 {
		limit = defaultContextMaxBytes
	}
	// Streaming adds transport fields not present in the SDK parameter JSON.
	limit -= 256
	size, err := measure(entries)
	if err != nil {
		return false, fmt.Errorf("构建模型请求: %w", err)
	}
	if size <= limit {
		return false, nil
	}
	lastUser := -1
	for i := len(entries) - 1; i >= 0; i-- {
		if entries[i].Message.OfUser != nil {
			lastUser = i
			break
		}
	}
	if lastUser < 0 {
		return false, fmt.Errorf("模型请求 %d 字节超过限制 %d 字节，且没有可安全分隔的用户轮次；请求未发送", size, limit)
	}
	clipped := append([]MessageEntry(nil), entries...)
	for i := 0; i < lastUser; i++ {
		tool := clipped[i].Message.OfTool
		if tool == nil {
			continue
		}
		text := tool.Content.OfString.Value
		if len(text) <= oldToolExcerptBytes {
			continue
		}
		end := oldToolExcerptBytes
		for end > 0 && !utf8.RuneStart(text[end]) {
			end--
		}
		excerpt := text[:end] + fmt.Sprintf("\n[宿主截取了此旧工具输出；原文共 %d 字节，完整内容仍在会话历史中。不得将片段当作完整证据。]", len(text))
		clipped[i].Message = Message(openai.ToolMessage(excerpt, tool.ToolCallID))
	}

	var boundaries []int
	pending := make(map[string]bool)
	for i, entry := range clipped {
		if entry.Message.OfUser != nil && len(pending) == 0 {
			boundaries = append(boundaries, i)
		}
		if assistant := entry.Message.OfAssistant; assistant != nil {
			for _, call := range assistant.ToolCalls {
				if id := call.GetID(); id != nil && *id != "" {
					pending[*id] = true
				}
			}
		}
		if tool := entry.Message.OfTool; tool != nil {
			delete(pending, tool.ToolCallID)
		}
	}
	if len(boundaries) == 0 {
		return false, fmt.Errorf("模型历史存在未配对的工具调用，无法安全精简；请求未发送，请核对执行状态")
	}
	notice := MessageEntry{ID: -1, Role: "developer", Message: Message(openai.DeveloperMessage(
		"上下文体积控制：较早的工具输出可能仅保留片段，较早的完整轮次可能已省略；当前轮次较早的页面观察结果也可能被省略。完整历史未删除。不得猜测遗漏内容或视工具成功为业务通过；旧页面快照和节点不能代表当前状态。继续执行前查阅工作记录和当前台账，核对设备现状及未确认副作用；不得自动重放未知操作。"))}
	candidate := func(start int) []MessageEntry {
		out := make([]MessageEntry, 0, len(clipped)-start+2)
		for _, entry := range clipped[:start] {
			if entry.Message.OfDeveloper != nil || entry.Message.OfSystem != nil {
				out = append(out, entry)
			}
		}
		out = append(out, notice)
		out = append(out, clipped[start:]...)
		return out
	}
	// Try the largest recent suffix first; all earlier turns can be omitted
	// only as complete units, initially preserving the current turn intact.
	// 先按目标体积搜索，留出余量；达不到目标时再退回硬上限，保证请求能发出去。
	search := func(budget int) (int, error) {
		lo, hi := 0, len(boundaries)-1
		best := -1
		for lo <= hi {
			mid := lo + (hi-lo)/2
			n, err := measure(candidate(boundaries[mid]))
			if err != nil {
				return -1, fmt.Errorf("构建精简后的模型请求: %w", err)
			}
			if n <= budget {
				best = mid
				hi = mid - 1
			} else {
				lo = mid + 1
			}
		}
		return best, nil
	}
	target := limit * compactTargetNumerator / compactTargetDenominator
	best, err := search(target)
	if err != nil {
		return false, err
	}
	if best < 0 && target < limit {
		best, err = search(limit)
		if err != nil {
			return false, err
		}
	}
	if best < 0 {
		// In long runs, older read-only page snapshots in the same
		// turn can dominate the request. Keep the latest result of each
		// observation tool and every action/error result intact.
		calls := make(map[string]string)
		counts := make(map[string]int)
		results := make(map[string]int)
		for _, entry := range clipped[lastUser:] {
			if assistant := entry.Message.OfAssistant; assistant != nil {
				for _, call := range assistant.ToolCalls {
					if function := call.OfFunction; function != nil {
						counts[function.ID]++
						calls[function.ID] = function.Function.Name
					}
				}
			}
			if tool := entry.Message.OfTool; tool != nil {
				results[tool.ToolCallID]++
			}
		}
		latest := make(map[string]int)
		for i := lastUser; i < len(clipped); i++ {
			if tool := clipped[i].Message.OfTool; tool != nil {
				name := calls[tool.ToolCallID]
				if counts[tool.ToolCallID] == 1 && results[tool.ToolCallID] == 1 && isPageObservation(name) {
					latest[name] = i
				}
			}
		}
		for i := lastUser; i < len(clipped); i++ {
			tool := clipped[i].Message.OfTool
			if tool == nil {
				continue
			}
			name := calls[tool.ToolCallID]
			text := tool.Content.OfString.Value
			if counts[tool.ToolCallID] != 1 || results[tool.ToolCallID] != 1 || !isPageObservation(name) ||
				i == latest[name] || strings.HasPrefix(text, "error: ") {
				continue
			}
			omitted := fmt.Sprintf("[宿主为控制请求体积省略了本轮较早的页面观察结果（%d 字节）；完整原文仍在会话历史中。不得猜测遗漏内容或复用旧快照、节点；需要时重新观察，先核对未确认的副作用，不得自动重放操作。]", len(text))
			if len(omitted) < len(text) {
				clipped[i].Message = Message(openai.ToolMessage(omitted, tool.ToolCallID))
			}
		}
		best, err = search(target)
		if err != nil {
			return false, err
		}
		if best < 0 && target < limit {
			best, err = search(limit)
			if err != nil {
				return false, err
			}
		}
	}
	if best < 0 {
		return false, fmt.Errorf("精简旧历史后，当前轮次、图片或工具定义仍超过 %d 字节的模型请求预算；请求未发送。请减少当前附件或调整 contextMaxBytes，先核对未确认的操作状态", limit)
	}
	if _, err := measure(candidate(boundaries[best])); err != nil {
		return false, fmt.Errorf("构建最终模型请求: %w", err)
	}
	return true, nil
}
