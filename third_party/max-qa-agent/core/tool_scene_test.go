package core

import (
	"strings"
	"testing"
	"time"
)

type sceneProbeTool struct {
	nameSpace string
}

func (p *sceneProbeTool) NameSpace() string { return p.nameSpace }
func (p *sceneProbeTool) Close()            {}
func (p *sceneProbeTool) Functions() ([]ToolDescriptor, error) {
	return []ToolDescriptor{
		{Name: "check", Description: p.nameSpace + " probe", InputSchema: map[string]any{"type": "object", "properties": map[string]any{}}},
		{Name: "act", Description: p.nameSpace + " probe", InputSchema: map[string]any{"type": "object", "properties": map[string]any{}}},
	}, nil
}
func (p *sceneProbeTool) Execute(action, callID, arguments string, timeout time.Duration) (string, error) {
	return "ok", nil
}

func sceneToolNames(t *testing.T, sn *Snapshot, tm *ToolManager, scenes map[string]bool) []string {
	t.Helper()
	tm.InstallToolScene(sn, scenes)
	names := make([]string, 0, len(*sn.Tool()))
	for _, tool := range *sn.Tool() {
		names = append(names, tool.OfFunction.Function.Name)
	}
	return names
}

func TestToolSceneTrimsUnrelatedFamilies(t *testing.T) {
	workspace := newWorkspace(t.TempDir())
	tm := newToolManager(workspace)
	for _, nameSpace := range []string{"qa", "android-mcp", "app-trace-mcp", "playwright", "business-code-mcp"} {
		tm.AddTool(nameSpace, &sceneProbeTool{nameSpace: nameSpace})
	}
	sn := NewSnapshot(workspace)

	all := sceneToolNames(t, sn, tm, nil)
	if len(all) != 10 {
		t.Fatalf("全量应下发 10 个定义，实际 %d", len(all))
	}

	android := sceneToolNames(t, sn, tm, map[string]bool{"android": true})
	joined := strings.Join(android, ",")
	if strings.Contains(joined, "playwright_") || strings.Contains(joined, "business-code-mcp_") {
		t.Fatalf("android 场景不应下发 web/code 族：%v", android)
	}
	if !strings.Contains(joined, "android-mcp_") || !strings.Contains(joined, "qa_") {
		t.Fatalf("android 场景缺少应有工具：%v", android)
	}
	if len(android) != 6 {
		t.Fatalf("android 场景应下发 6 个定义（qa+android-mcp+app-trace-mcp），实际 %d", len(android))
	}

	// 二次下发必须可重复调用且顺序稳定，否则前缀缓存每轮失效。
	again := sceneToolNames(t, sn, tm, map[string]bool{"android": true})
	if strings.Join(again, ",") != joined {
		t.Fatalf("重复下发结果不一致：%v vs %v", android, again)
	}

	// 已下发族在补发后应恢复。
	withWeb := sceneToolNames(t, sn, tm, map[string]bool{"android": true, "web": true})
	if !strings.Contains(strings.Join(withWeb, ","), "playwright_") {
		t.Fatalf("补发 web 后仍缺少 playwright：%v", withWeb)
	}
}

func TestDetectToolScenes(t *testing.T) {
	cases := []struct {
		input string
		want  string
	}{
		{"跑一下 GPOS 台式机点单用例，设备 D3 PRO", "android"},
		{"用浏览器打开 https://example.com 验证下单页", "web"},
		{"在 retail/src 定位后端代码，对照 2.15.0 分支", "code"},
		{"按 Mind 里的需求文档和测试用例核验自助餐", "mind"},
		{"打开 https://mind.maxiot-inc.com/docs/abc 执行收银测试用例", "android,mind,web"},
		{"帮我看下今天的天气", "all"},
	}
	for _, c := range cases {
		got := toolSceneNames(detectToolScenes(c.input))
		if got != c.want {
			t.Errorf("输入 %q 判定为 %q，期望 %q", c.input, got, c.want)
		}
	}
}

func TestResolveToolScenesHonoursConfig(t *testing.T) {
	if scenes := resolveToolScenes("all", "跑 GPOS 台式机用例"); scenes != nil {
		t.Fatalf("配置 all 时应全量，实际 %v", scenes)
	}
	scenes := resolveToolScenes("web,code", "跑 GPOS 台式机用例")
	if !scenes["web"] || !scenes["code"] || scenes["android"] {
		t.Fatalf("配置指定场景未生效：%v", scenes)
	}
}

func TestDeveloperPromptReplacesStaleVersion(t *testing.T) {
	snapshot := NewSnapshot(newWorkspace(t.TempDir()))
	plugin := &DeveloperPromptPlugin{}
	stale := snapshot.NewDeveloperMsg(developerPromptMarker + "\n\n旧版规则：已被新版取代。")
	snapshot.AddMessage(*stale)
	snapshot.AddMessage(snapshot.NewUserMsg("execute selected test cases"))

	current := plugin.OnPrompt(snapshot)
	if current == nil {
		t.Fatal("旧版常驻指令在场时应插入当前版本")
	}
	if !(*snapshot.message)[0].Removed {
		t.Fatal("旧版常驻指令应标记移除，否则每轮重复计费")
	}
	snapshot.AddMessage(*current)
	before := len(*snapshot.message)
	if plugin.OnPrompt(snapshot) != nil || len(*snapshot.message) != before {
		t.Fatal("当前版本已存在时不得重复插入")
	}
}

func TestDeveloperPromptKeepsCompactionNotice(t *testing.T) {
	snapshot := NewSnapshot(newWorkspace(t.TempDir()))
	plugin := &DeveloperPromptPlugin{}
	snapshot.AddMessage(*snapshot.NewDeveloperMsg("上下文体积控制：较早的工具输出可能仅保留片段。"))
	plugin.OnPrompt(snapshot)
	if (*snapshot.message)[0].Removed {
		t.Fatal("裁剪说明不是旧版常驻指令，不应被移除")
	}
}

func TestDetectToolScenesFromDeviceSerial(t *testing.T) {
	for _, input := range []string{"VA04263J40623", "DP03261F10437", "设备号 va04263j40623 再试一次"} {
		scenes := detectToolScenes(input)
		if !scenes["android"] {
			t.Fatalf("%q 应识别为 android 场景，实际 %v", input, scenes)
		}
	}
	if scenes := detectToolScenes("好的"); len(scenes) != 0 {
		t.Fatalf("普通短句不应判定出场景，实际 %v", scenes)
	}
}

func TestStickyToolScenes(t *testing.T) {
	android := map[string]bool{"android": true}
	// 判不出场景时沿用上一轮，避免工具定义在任务中途从 68 跳到 110 个。
	if got := stickyToolScenes("auto", nil, android); !sameToolScenes(got, android) {
		t.Fatalf("应沿用上一轮场景，实际 %v", got)
	}
	// 显式 all 模式必须回到全量。
	if got := stickyToolScenes("all", nil, android); got != nil {
		t.Fatalf("all 模式应返回全量，实际 %v", got)
	}
	// 新判定出的场景优先。
	web := map[string]bool{"web": true}
	if got := stickyToolScenes("auto", web, android); !sameToolScenes(got, web) {
		t.Fatalf("新判定应生效，实际 %v", got)
	}
	// 首轮没有历史，判不出就是全量。
	if got := stickyToolScenes("auto", nil, nil); got != nil {
		t.Fatalf("首轮判不出应全量，实际 %v", got)
	}
}
