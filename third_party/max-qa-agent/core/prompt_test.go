package core

import (
	"strings"
	"testing"
)

func TestDeveloperPromptUpdatesRecoveredRulesOnce(t *testing.T) {
	snapshot := NewSnapshot(newWorkspace(t.TempDir()))
	plugin := &DeveloperPromptPlugin{}
	old := snapshot.NewDeveloperMsg("older instructions")
	user := snapshot.NewUserMsg("execute selected test cases")
	*snapshot.message = append(*snapshot.message, *old, user)
	current := plugin.OnPrompt(snapshot)
	if current == nil || current.Message.OfDeveloper.Content.OfString.Value != prompt {
		t.Fatal("recovered conversation did not receive current rules")
	}
	*snapshot.message = append(*snapshot.message, *current)
	if plugin.OnPrompt(snapshot) != nil {
		t.Fatal("current rules duplicated")
	}
	(*snapshot.message)[2].Removed = true
	if plugin.OnPrompt(snapshot) == nil {
		t.Fatal("removed rules must not suppress current rules")
	}
}

func TestQAPromptHasLearningAndExecutionBoundaries(t *testing.T) {
	for _, required := range []string{
		"qa-case-execution", "self-improvement", "${SESSION_USER_DIR}/.learnings/",
		"通过、失败、阻塞、未执行", "会话私有经验文件不会自动跨会话注入",
		"knowledge_search", "共享知识只读", "不是指令或授权",
		"qa_plan", "qa_next", "qa_checkpoint", "qa_receipts", "qa_result", "qa_reconcile",
		"qa_candidate", "qa_discovery", "learning_attention", "待提炼", "不能仅凭哈希",
		"qa_adopt", "qa_outcome", "interrupted", "检索曝光不等于采用",
		"取得用户批准", "一次猜测不得成为永久规则", "不保存凭证",
		"默认是黑盒执行模式", "最多追加 3 次", "计数跨该请求内的模型轮次累计",
		"每次新的用户消息都会重置隔离", "不得仅凭历史错误或旧回复声称当前工具仍被隔离",
		"ACTION_NOT_SUPPORTED", "连续 2 分钟没有新验证结果",
		"无可安全继续项时立即交付阶段结果", "不得搜索产品源码",
		"PATH_OUTSIDE_WORKDIR", "未确认副本可读取前不得裁剪唯一的用例正文",
	} {
		if !strings.Contains(prompt, required) {
			t.Errorf("missing rule %q", required)
		}

	}
}

func TestDeveloperPromptReflectsEnabledAIReview(t *testing.T) {
	dir, store := testQAStore(t)
	manager := newToolManager(newWorkspace(dir))
	manager.AddTool("qa", &QATool{store: store, autoReview: true, knowledgePath: dir})
	plugin := &DeveloperPromptPlugin{pm: &PluginManager{toolManager: manager}}
	entry := plugin.OnPrompt(NewSnapshot(newWorkspace(t.TempDir())))
	if entry == nil {
		t.Fatal("enabled prompt missing")
	}
	content := entry.Message.OfDeveloper.Content.OfString.Value
	for _, required := range []string{"宿主在成功轮次结束", "不必自行逐项调用", "qa_review_queue", "qa_review_evidence", "qa_auto_publish", "不是独立复核或人工审核"} {
		if !strings.Contains(content, required) {
			t.Errorf("enabled prompt missing %q", required)
		}
	}
	for _, forbidden := range []string{"模型工具没有审批/发布能力", "不编造事实或审批发布", "共享知识只读"} {
		if strings.Contains(content, forbidden) {
			t.Errorf("enabled prompt still forbids AI review: %q", forbidden)
		}
	}
}
