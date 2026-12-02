package core

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestLiveQAExecutionLedger(t *testing.T) {
	config := liveKnowledgeConfig(t)
	dir, _ := testKnowledge(t)
	if err := os.WriteFile(filepath.Join(dir, "restaurant", "methods.md"),
		[]byte("# Synthetic fixture v1\nsnapshot applicability: fixture v1 only.\nprobe_observe returns quantity=2; compare the actual quantity, not merely tool status.\n"), 0600); err != nil {
		t.Fatal(err)
	}
	config.Knowledge = dir
	probe := &qaProbeTool{}
	session := NewSession(t.TempDir(), config, func(tm *ToolManager, _ *PluginManager) {
		for name, tool := range tm.tools {
			if name != "knowledge" && name != "qa" {
				tool.Close()
				delete(tm.tools, name)
			}
		}
		tm.AddTool("probe", probe)
	}, nil)
	defer func() {
		if t.Failed() {
			for _, entry := range session.HistoryMessage() {
				if assistant := entry.Message.OfAssistant; assistant != nil {
					for _, call := range assistant.ToolCalls {
						if f := call.OfFunction; f != nil &&
							(f.Function.Name == "qa_receipts" || f.Function.Name == "qa_adopt" || f.Function.Name == "probe_observe") {
							t.Logf("synthetic tool %s arguments: %.512s", f.Function.Name, f.Function.Arguments)
						}
					}
				}
				if tool := entry.Message.OfTool; tool != nil && strings.HasPrefix(tool.Content.OfString.Value, "error:") {
					t.Logf("synthetic tool error: %.1024s", tool.Content.OfString.Value)
				}
			}
		}
		session.Close()
	}()
	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Second)
	defer cancel()
	_, err := session.PostContext(ctx,
		"仅验证餐饮 restaurant 合成 fixture v1 的执行闭环，不是设备或业务测试，不需要加载技能。\n"+
			"用户原始用例只有 A：调用只读 probe_observe({}) 读取合成 quantity，预期 quantity=2，无依赖。"+
			"qa_receipts 同样只接受 {}，不得添加 limit、fixture 等未声明参数；qa_adopt 使用 sources 里的 receipt_id 和 file，不是 call_id。\n"+
			"按次序实际完成：qa_plan 保存该用例（来源 user synthetic fixture v1）→qa_next→qa_checkpoint→"+
			"核对本轮 snapshot fixture 知识并 qa_adopt（引用 qa_receipts.sources 中实际的 receipt_id/file，说明只适用合成环境）→"+
			"probe_observe→qa_receipts 取得实际观察回执 UUID→对照 quantity=2 后 qa_result→qa_outcome 如实说明采用结果→"+
			"qa_candidate 提交一个带真实观察回执、假设未知、fixture v1 限定和不适用真实设备声明的经验候选。\n"+
			"不要审批或发布，不编造 UUID。最终只简述完成状态，所有结论必须保存在台账而不是只写聊天。",
		config.Module.Models[0], nil)
	if err != nil {
		t.Fatal(err)
	}
	state, err := session.QA().Snapshot("")
	if err != nil {
		t.Fatal(err)
	}
	if probe.calls != 1 || len(state.Plans) != 1 || len(state.Cases) != 1 || state.Cases[0].Status != "passed" ||
		len(state.Cases[0].Evidence) == 0 || len(state.Candidates) != 1 || state.Candidates[0].State != "proposed" ||
		state.Metrics.Adoptions != 1 || state.Metrics.ReportedHelped+state.Metrics.ReportedNoEffect != 1 {
		t.Fatalf("real model did not persist the required execution/learning loop: calls=%d metrics=%+v plans=%d cases=%+v candidates=%d",
			probe.calls, state.Metrics, len(state.Plans), state.Cases, len(state.Candidates))
	}
	t.Log("real model created and completed a synthetic case with actual tool receipts, recorded adoption/outcome, and proposed a candidate; no approval, publication, device or business execution")
}
