package core

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func testKnowledge(t *testing.T) (string, *KnowledgeTool) {
	t.Helper()
	dir := t.TempDir()
	for _, id := range []string{"restaurant", "retail"} {
		project := filepath.Join(dir, id)
		if err := os.Mkdir(project, 0700); err != nil {
			t.Fatal(err)
		}

		metadata := fmt.Sprintf(`{"id":%q,"name":%q,"aliases":[%q]}`, id, id, map[string]string{
			"restaurant": "餐饮", "retail": "零售",
		}[id])
		for file, text := range map[string]string{
			"project.json": metadata,
			"README.md":    "# " + id + "\nUse methods.md for evidence and version requirements.\n",
			"methods.md":   "# " + id + "\n快照 snapshot evidence-" + id + "\nVersion: MCP v2 only; revalidate before use.\n",
		} {
			if err := os.WriteFile(filepath.Join(project, file), []byte(text), 0600); err != nil {
				t.Fatal(err)
			}
		}
	}
	tool, err := NewKnowledgeTool(dir)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(tool.Close)
	return dir, tool
}

func TestKnowledgeBundledBusinessTopicsAreRetrievable(t *testing.T) {
	tool, err := NewKnowledgeTool("../knowledge")
	if err != nil {
		t.Fatal(err)
	}
	defer tool.Close()
	for _, sample := range []struct{ query, file string }{
		{"Web 页面地图 商品管理 营业概览 创建商品 横屏 竖屏", "pages-web.md"},
		{"POS 手持 台式 页面地图 独立详情 订单入口", "pages-pos.md"},
		{"历史用例执行 固定计价 草稿 真实订单 冻结数据集", "execution-knowledge.md"},
	} {
		t.Run(sample.file, func(t *testing.T) {
			args, _ := json.Marshal(map[string]string{"project": "xinwu-restaurant", "query": sample.query})
			result, err := tool.Execute("search", "actual-shared-files", string(args), time.Second)
			if err != nil {
				t.Fatal(err)
			}
			var hits []knowledgeExcerpt
			if err := json.Unmarshal([]byte(result), &hits); err != nil {
				t.Fatal(err)
			}
			found := false
			for _, hit := range hits {
				if hit.File == sample.file {
					data, err := os.ReadFile(filepath.Join("../knowledge/restaurant", hit.File))
					if err != nil || hit.SHA256 != fmt.Sprintf("%x", sha256.Sum256(data)) {
						t.Fatal("retrieved source identity does not match the real shared file")
					}
					found = true
				}
			}
			if !found {
				t.Fatalf("topic missing from actual bounded retrieval: %s", result)
			}
		})
	}
}

func TestKnowledgeSearchReadAndBounds(t *testing.T) {
	dir, tool := testKnowledge(t)
	result, err := tool.Execute("search", "", `{"project":"restaurant","query":"餐饮快照 snapshot"}`, time.Second)
	if err != nil || !strings.Contains(result, "evidence-restaurant") || strings.Contains(result, "evidence-retail") {
		t.Fatalf("project-scoped retrieval: %s, %v", result, err)
	}
	var hits []knowledgeExcerpt
	if err := json.Unmarshal([]byte(result), &hits); err != nil {
		t.Fatal(err)
	}
	if len(hits) == 0 || len(hits) > 4 || len(hits[0].SHA256) != 64 || hits[0].Line < 1 {
		t.Fatalf("missing bounded source metadata: %+v", hits)
	}
	for _, args := range []string{
		`{"project":"../retail","file":"methods.md","offset":1}`,
		`{"project":"restaurant","file":"../retail/methods.md","offset":1}`,
		`{"project":"restaurant","file":"/etc/passwd","offset":1}`,
		`{"project":"restaurant","file":"project.json","offset":1}`,
		`{"project":"restaurant","file":"methods.md","offset":0}`,
		`{"project":"restaurant","file":"methods.md","offset":999}`,
		`{"project":"missing","file":"methods.md","offset":1}`,
	} {
		if _, err := tool.Execute("read", "", args, time.Second); err == nil {
			t.Errorf("invalid access succeeded: %s", args)
		}
	}
	for _, action := range []string{"write", "remove", "append"} {
		if _, err := tool.Execute(action, "", `{}`, time.Second); err == nil {
			t.Errorf("shared knowledge accepted mutation %s", action)
		}
	}
	if err := os.Symlink(filepath.Join(dir, "retail", "methods.md"), filepath.Join(dir, "restaurant", "alias.md")); err != nil {
		t.Fatal(err)
	}
	if _, err := tool.Execute("read", "", `{"project":"restaurant","file":"alias.md","offset":1}`, time.Second); err == nil {
		t.Fatal("symlink crossed project boundary")
	}
	if _, err := tool.Execute("search", "", `{"project":"restaurant","query":"snapshot"}`, time.Second); err == nil {
		t.Fatal("search silently read or skipped a symlink")
	}
}

func TestKnowledgeProjectIDSurvivesDirectoryRename(t *testing.T) {
	dir, tool := testKnowledge(t)
	if err := os.Rename(filepath.Join(dir, "restaurant"), filepath.Join(dir, "renamed")); err != nil {
		t.Fatal(err)
	}
	result, err := tool.Execute("read", "", `{"project":"restaurant","file":"methods.md","offset":1}`, time.Second)
	if err != nil || !strings.Contains(result, "evidence-restaurant") {
		t.Fatalf("stable project ID did not resolve renamed directory: %s %v", result, err)
	}
	if _, err := tool.Execute("read", "", `{"project":"renamed","file":"methods.md","offset":1}`, time.Second); err == nil {
		t.Fatal("directory name was accepted as an unregistered project ID")
	}
	if err := os.WriteFile(filepath.Join(dir, "retail", "project.json"),
		[]byte(`{"id":"restaurant","name":"duplicate"}`), 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := NewKnowledgeTool(dir); err == nil {
		t.Fatal("duplicate project IDs were accepted")
	}
}

func TestKnowledgeOversizeAndCancellation(t *testing.T) {
	dir, tool := testKnowledge(t)
	data := strings.Repeat("snapshot 快照\n", 8000)
	if err := os.WriteFile(filepath.Join(dir, "restaurant", "large.md"), []byte(data), 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := tool.Execute("search", "", `{"project":"restaurant","query":"snapshot"}`, time.Second); err == nil {
		t.Fatal("oversized knowledge silently truncated")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := tool.ExecuteContext(ctx, "list", "", `{}`, time.Second); err != context.Canceled {
		t.Fatalf("cancellation lost: %v", err)
	}
}

func TestKnowledgeRegistrationValidationAndLiveRefresh(t *testing.T) {
	dir, tool := testKnowledge(t)
	workspace := newWorkspace(t.TempDir())
	tm := newToolManager(workspace)
	tm.AddTool("knowledge", tool)
	if _, err := tm.Call("knowledge_list", "list", `{}`, time.Second); err != nil {
		t.Fatal(err)
	}
	if _, err := tm.Call("knowledge_read", "bad", `{"project":"restaurant","file":"methods.md","offset":"1"}`, time.Second); err == nil {
		t.Fatal("invalid parameter type dispatched")
	}
	if err := os.WriteFile(filepath.Join(dir, "restaurant", "methods.md"), []byte("Updated snapshot evidence"), 0600); err != nil {
		t.Fatal(err)
	}
	result, err := tm.Call("knowledge_read", "read", `{"project":"restaurant","file":"methods.md","offset":1}`, time.Second)
	if err != nil || !strings.Contains(result, "Updated snapshot evidence") {
		t.Fatalf("knowledge changes not visible: %s %v", result, err)
	}
	if err := os.WriteFile(filepath.Join(dir, "restaurant", "project.json"), []byte(`{"id":"wrong"}`), 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := NewKnowledgeTool(dir); err == nil {
		t.Fatal("invalid metadata accepted")
	}
}

func TestKnowledgeMatchDoesNotChooseAmbiguousProject(t *testing.T) {
	_, tool := testKnowledge(t)
	projects, err := tool.projects()
	if err != nil {
		t.Fatal(err)
	}
	if got := knowledgeProjectMatch(projects, "帮我测一下"); len(got) != 0 {
		t.Fatal("unmentioned project guessed")
	}
	if got := knowledgeProjectMatch(projects, "餐饮和零售都要测"); len(got) != 2 {
		t.Fatalf("ambiguous request guessed a single project: %v", got)
	}
}

func TestKnowledgePreloadUnknownAndAmbiguousProjects(t *testing.T) {
	dir, _ := testKnowledge(t)
	session := NewSession(t.TempDir(), Config{Knowledge: dir, Skills: t.TempDir()}, nil, nil)
	defer session.Close()
	for _, input := range []string{"帮我测一下", "餐饮和零售都要测"} {
		session.before(session.contextData.NewUserMsg(input))
		if err := session.preloadKnowledge(context.Background(), input); err != nil {
			t.Fatal(err)
		}
		history := session.HistoryMessage()
		call := history[len(history)-2].Message.OfAssistant.ToolCalls[0]
		if call.OfFunction == nil || call.OfFunction.Function.Name != "knowledge_list" {
			t.Fatalf("ambiguous or unknown project not restricted to catalog: %+v", call)
		}
	}
}

func TestKnowledgeSearchResultSizeAndUTF8(t *testing.T) {
	dir, tool := testKnowledge(t)
	text := strings.Repeat("快照 snapshot "+strings.Repeat("测", 800)+"\n", 12)
	if err := os.WriteFile(filepath.Join(dir, "restaurant", "methods.md"), []byte(text), 0600); err != nil {
		t.Fatal(err)
	}
	output, err := tool.Execute("search", "", `{"project":"restaurant","query":"快照 snapshot"}`, time.Second)
	if err != nil || len(output) > 8000 || !json.Valid([]byte(output)) {
		t.Fatalf("retrieval output exceeded bound or invalid JSON: bytes=%d error=%v", len(output), err)
	}
	var hits []knowledgeExcerpt
	if err := json.Unmarshal([]byte(output), &hits); err != nil {
		t.Fatal(err)
	}
	for _, hit := range hits {
		if strings.ContainsRune(hit.Text, '\ufffd') {
			t.Fatal("UTF-8 character was split while truncating evidence")
		}
	}
}

func TestKnowledgeReadPaginationPreservesLongLines(t *testing.T) {
	dir, tool := testKnowledge(t)
	for _, text := range []string{
		strings.Repeat("测a", 1600) + "\nend\n",
		strings.Repeat("a", 1600) + "\n" + strings.Repeat("x\n", 18),
		strings.Repeat("一行\n", 20),
	} {
		if err := os.WriteFile(filepath.Join(dir, "restaurant", "methods.md"), []byte(text), 0600); err != nil {
			t.Fatal(err)
		}
		var actual strings.Builder
		pages := 0
		for line, column := 1, 1; line != 0; {
			args := fmt.Sprintf(`{"project":"restaurant","file":"methods.md","offset":%d,"column":%d}`, line, column)
			output, err := tool.Execute("read", "", args, time.Second)
			if err != nil {
				t.Fatal(err)
			}
			var page knowledgeExcerpt
			if err := json.Unmarshal([]byte(output), &page); err != nil {
				t.Fatal(err)
			}
			if len(page.Text) > 1600 || page.Line != line || page.Column != column ||
				page.SHA256 != fmt.Sprintf("%x", sha256.Sum256([]byte(text))) {
				t.Fatal("invalid page bound, position or content hash")
			}
			actual.WriteString(page.Text)
			line, column = page.NextLine, page.NextColumn
			pages++
			if pages > 30 {
				t.Fatal("pagination failed to advance")
			}
		}
		if actual.String() != text {
			t.Fatal("pagination lost or duplicated characters or line separators")
		}
	}
}

func TestKnowledgePreloadFailureStopsBeforeModel(t *testing.T) {
	dir, _ := testKnowledge(t)
	var requests atomic.Int32
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests.Add(1)
		http.Error(w, "unexpected model request", http.StatusBadRequest)
	}))
	defer model.Close()
	config := Config{Knowledge: dir, Skills: t.TempDir(), Module: ModelConfig{
		BaseUrl: model.URL, Models: []string{"test"}, IsChatModel: true,
	}}
	session := NewSession(t.TempDir(), config, nil, nil)
	defer session.Close()
	if err := os.WriteFile(filepath.Join(dir, "restaurant", "methods.md"),
		[]byte(strings.Repeat("x", knowledgeFileLimit+1)), 0600); err != nil {
		t.Fatal(err)
	}
	_, err := session.Post("餐饮 snapshot", "test", nil)
	if err == nil || !strings.Contains(err.Error(), "preload project knowledge") || requests.Load() != 0 {
		t.Fatalf("knowledge failure not surfaced before model call: %v, requests=%d", err, requests.Load())
	}
	history := session.HistoryMessage()
	last := history[len(history)-1].Message.OfTool
	if last == nil || !strings.Contains(last.Content.OfString.Value, "error:") {
		t.Fatal("knowledge tool failure was not persisted")
	}
}

func TestKnowledgeDisabledPreservesSessionBehavior(t *testing.T) {
	session := NewSession(t.TempDir(), Config{Skills: t.TempDir()}, nil, nil)
	defer session.Close()
	before := len(session.HistoryMessage())
	if err := session.preloadKnowledge(context.Background(), "餐饮 snapshot"); err != nil {
		t.Fatal(err)
	}
	if session.knowledge != nil || session.toolManager.tools["knowledge"] != nil ||
		len(session.HistoryMessage()) != before {
		t.Fatal("unconfigured knowledge changed session tools or history")
	}
}

func TestFreshAndRestoredSessionPreloadsActualKnowledge(t *testing.T) {
	dir, _ := testKnowledge(t)
	requests := 0
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests++
		var request struct {
			Messages []struct {
				Role    string          `json:"role"`
				Content json.RawMessage `json:"content"`
			} `json:"messages"`
		}
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
			t.Error(err)
		}
		found := false
		for _, message := range request.Messages {
			if message.Role == "tool" && strings.Contains(string(message.Content), "evidence-restaurant") {
				found = true
			}
		}
		if !found {
			t.Error("model called without real knowledge evidence")
		}
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, "data: {\"id\":\"knowledge-test\",\"object\":\"chat.completion.chunk\",\"model\":\"test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Read project evidence; verify current version.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
	}))
	defer model.Close()
	config := Config{Knowledge: dir, Skills: t.TempDir(), Module: ModelConfig{
		BaseUrl: model.URL, Models: []string{"test"}, IsChatModel: true,
	}}
	sessionDir := t.TempDir()
	session := NewSession(sessionDir, config, nil, nil)
	if _, err := session.Post("餐饮 snapshot 快照测试", "test", nil); err != nil {
		session.Close()
		t.Fatal(err)
	}
	session.Close()
	resumed := ResumeSession(sessionDir, config, nil, nil)
	defer resumed.Close()
	if _, err := resumed.Post("继续 snapshot 快照核验", "test", nil); err != nil {
		t.Fatal(err)
	}
	if requests != 2 {
		t.Fatalf("unexpected model requests: %d", requests)
	}
	history := resumed.HistoryMessage()
	pairs := 0
	for i, entry := range history {
		if entry.Role == "tool" && strings.HasPrefix(entry.Message.OfTool.ToolCallID, "host-knowledge-") {
			pairs++
			if i == 0 || history[i-1].Message.OfAssistant == nil {
				t.Fatal("host retrieval lacks a corresponding actual tool-call record")
			}
		}
	}
	if pairs != 2 {
		t.Fatalf("retrieval was not persisted exactly once per turn: %d", pairs)
	}
}
